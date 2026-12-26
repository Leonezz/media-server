//! Read the peer's ordered QUIC stream directly so the assertions do not
//! depend on the application decoder or its buffering policy.

use super::*;
use crate::{connection_driver::PendingBiOpen, moqt_engine::OutboundSubgroupKey};
use moq_formats::{
    primitives::{PublisherPriority, SubgroupId, TrackAlias},
    transport::data_streams::{SubgroupHeader, SubgroupIdMode},
};

#[derive(Default)]
struct Capture {
    bytes: Vec<u8>,
    reset: Option<(u64, u64)>,
}

impl Capture {
    fn read(&mut self, receiver: &mut Peer, now: Instant, id: StreamId) {
        let (ch, drv) = receiver.state.as_mut().unwrap();
        let conn = &mut drv.conn;
        if conn.poll_timeout().is_some_and(|due| due <= now) {
            conn.handle_timeout(now);
        }
        while let Some(event) = conn.poll() {
            match event {
                Event::Stream(StreamEvent::Opened { dir }) => {
                    while let Some(opened) = conn.streams().accept(dir) {
                        assert_eq!(opened, id);
                    }
                }
                Event::ConnectionLost { reason } => panic!("receive failed {reason:?}"),
                _ => {}
            }
        }
        while let Some(event) = conn.poll_endpoint_events() {
            if let Some(reply) = receiver.ep.handle_event(*ch, event) {
                conn.handle_event(reply);
            }
        }
        if self.reset.is_some() {
            return;
        }
        let mut recv = conn.recv_stream(id);
        let Ok(mut chunks) = recv.read(true) else {
            return;
        };
        loop {
            match chunks.next(8192) {
                Ok(Some(chunk)) => self.bytes.extend_from_slice(&chunk.bytes),
                Ok(None) => panic!("unexpected FIN instead of reliable reset"),
                Err(ReadError::Blocked) => break,
                Err(ReadError::Reset {
                    error_code,
                    final_size,
                }) => {
                    self.reset = Some((error_code.into_inner(), final_size));
                    break;
                }
            }
        }
        let _ = chunks.finalize();
    }
}

fn expect_reset(
    mut now: Instant,
    mut sender: Peer,
    mut receiver: Peer,
    id: StreamId,
    prefix: &[u8],
    wire_error: u64,
    final_size: usize,
) {
    let mut capture = Capture::default();
    let mut drop_reset = true;
    let mut checked_duplicate = false;
    for _ in 0..2000 {
        now += Duration::from_millis(1);
        sender.events(now);
        let drv = sender.driver();
        if drv.reliable.awaiting_ack.contains(&id) && !checked_duplicate {
            assert!(drv.has_pending_delivery());
            assert!(!drv.send_buffers.contains_key(&id));
            assert!(!drv.reliable.prefixes.contains_key(&id));
            // A duplicate cancellation or STOP must not accidentally reduce
            // the original reliable offset, even with a different error code.
            drv.reset_outbound(now, id, StreamResetErrorCode::SessionClosed);
            drv.stop_outbound(now, id, Some(VarInt::from_u32(251)));
            checked_duplicate = true;
        }
        if capture.reset.is_none() {
            assert!(drv.has_pending_delivery());
        }
        for packet in sender.packets(now, &mut drop_reset) {
            receiver.receive(now, sender.addr, packet);
        }
        capture.read(&mut receiver, now, id);
        receiver.send(now, &mut sender);
        if capture.reset.is_some() && !sender.driver().has_pending_delivery() {
            break;
        }
    }
    assert!(checked_duplicate && !drop_reset);
    assert_eq!(capture.bytes, prefix);
    assert_eq!(capture.reset, Some((wire_error, final_size as u64)));
    assert_eq!(receiver.driver().conn.stats().frame_rx.reset_stream, 0);
    assert!(receiver.driver().conn.stats().frame_rx.reset_stream_at >= 1);
    assert!(sender.driver().conn.stats().frame_tx.reset_stream_at >= 2);
    assert!(!sender.driver().has_pending_delivery());
    assert!(!sender.driver().reset_in_progress(id));
    assert_eq!(sender.driver().delivery.unacknowledged_fins(), 0);
}

fn wt_or_raw(alpn: &[u8], header: &[u8], code: StreamResetErrorCode) -> (Vec<u8>, u64) {
    if alpn == ALPN_H3 {
        (
            [&[0x40, 0x54, 0][..], header].concat(),
            wt_stream_error_to_h3(code.to_code() as u32),
        )
    } else {
        (header.to_vec(), code.to_code())
    }
}

#[test]
fn failed_fill_is_attributable_even_when_a_multibyte_request_id_is_split() {
    let request_id = RequestId(1 << 29);
    let header = FetchHeader { request_id }.encode_to_bytes().unwrap();
    for alpn in [ALPN_H3, ALPN_MOQT] {
        let (prefix, code) = wt_or_raw(alpn, &header, StreamResetErrorCode::InternalError);
        for credit in [1, prefix.len() - 1, 1024] {
            let (now, client, mut server) = pair(alpn, credit as u32);
            let drv = server.driver();
            drv.pending_uni_opens.push_back(PendingUniOpen {
                context: OutboundUniContext::Fetch {
                    request_id,
                    priority: 1,
                },
                initial_bytes: header.clone(),
                fin: false,
            });
            drv.try_open_queued_uni_streams(now);
            let id = if credit < prefix.len() {
                assert!(drv.reliable.awaiting_ack.is_empty());
                let id = drv.delivery.fetch_streams(request_id)[0];
                assert_eq!(drv.reliable.prefixes[&id].accepted, credit);
                assert!(drv.send_buffers[&id].reset.is_none());
                id
            } else {
                assert!(drv.delivery.fetch_streams(request_id).is_empty());
                *drv.reliable.awaiting_ack.iter().next().unwrap()
            };
            expect_reset(now, server, client, id, &prefix, code, prefix.len());
        }
    }
}

#[test]
fn cancelled_fetch_retains_only_the_header_before_and_after_fin_submission() {
    let request_id = RequestId(128);
    let header = FetchHeader { request_id }.encode_to_bytes().unwrap();
    let body = vec![0xda; 2048];
    for alpn in [ALPN_H3, ALPN_MOQT] {
        let (prefix, code) = wt_or_raw(alpn, &header, StreamResetErrorCode::Cancelled);
        let full = prefix.len() + body.len();
        for credit in [1, prefix.len() - 1, prefix.len(), prefix.len() + 10, full] {
            let (now, client, mut server) = pair(alpn, credit as u32);
            let drv = server.driver();
            drv.pending_uni_opens.push_back(PendingUniOpen {
                context: OutboundUniContext::Fetch {
                    request_id,
                    priority: 1,
                },
                initial_bytes: Bytes::from([header.as_ref(), &body].concat()),
                fin: true,
            });
            drv.try_open_queued_uni_streams(now);
            let id = drv.delivery.fetch_streams(request_id)[0];
            assert_eq!(
                drv.delivery.unacknowledged_fins(),
                usize::from(credit == full)
            );
            drv.cancel_fetch(now, request_id);
            assert!(drv.delivery.fetch_streams(request_id).is_empty());
            assert_eq!(drv.delivery.unacknowledged_fins(), 0);
            if credit < prefix.len() {
                let buf = &drv.send_buffers[&id];
                assert!(buf.reset.is_some() && !buf.fin_pending);
                assert_eq!(
                    buf.partial
                        .iter()
                        .chain(&buf.chunks)
                        .map(Bytes::len)
                        .sum::<usize>(),
                    prefix.len() - credit
                );
            }
            expect_reset(
                now,
                server,
                client,
                id,
                &prefix,
                code,
                credit.max(prefix.len()),
            );
        }
    }
}

#[test]
fn variable_subgroup_header_is_preserved_without_its_first_object() {
    let key = OutboundSubgroupKey {
        track_alias: TrackAlias(5000),
        group_id: GroupId(1 << 30),
        subgroup_id: SubgroupId(32768),
    };
    let hdr = SubgroupHeader {
        track_alias: key.track_alias,
        group_id: key.group_id,
        subgroup_id_mode: SubgroupIdMode::Explicit(key.subgroup_id),
        publisher_priority: Some(PublisherPriority(19)),
        has_properties: true,
        end_of_group_on_fin: true,
        first_object: false,
    }
    .encode_to_bytes()
    .unwrap();
    for alpn in [ALPN_H3, ALPN_MOQT] {
        let (prefix, code) = wt_or_raw(alpn, &hdr, StreamResetErrorCode::Cancelled);
        let (now, mut client, server) = pair(alpn, 2);
        let drv = client.driver();
        drv.moqt = None;
        drv.pending_uni_opens.push_back(PendingUniOpen {
            context: OutboundUniContext::Subgroup {
                key,
                track_kind: MoqStandardTrackKind::Video,
                priority: 1,
            },
            initial_bytes: Bytes::from([hdr.as_ref(), &[0xaa; 4096]].concat()),
            fin: false,
        });
        drv.try_open_queued_uni_streams(now);
        let id = *drv
            .send_buffers
            .keys()
            .find(|id| id.dir() == Dir::Uni)
            .unwrap();
        drv.reset_outbound(now, id, StreamResetErrorCode::Cancelled);
        assert_eq!(drv.stream_progress().released_bytes, 0);
        assert!(!drv.delivery.subgroups.pending());
        expect_reset(now, client, server, id, &prefix, code, prefix.len());
    }
}

#[test]
fn initiating_bidi_reset_reliably_delivers_the_wt_header_only() {
    let (now, mut client, server) = pair(ALPN_H3, 1);
    let drv = client.driver();
    drv.moqt = None;
    drv.pending_bi_opens.push_back(PendingBiOpen {
        request_id: RequestId(0),
        initial_bytes: Bytes::from_static(b"request cancelled"),
    });
    drv.try_open_queued_bi_streams(now);
    let id = *drv
        .send_buffers
        .keys()
        .find(|id| id.dir() == Dir::Bi)
        .unwrap();
    drv.reset_outbound(now, id, StreamResetErrorCode::Cancelled);
    let code = wt_stream_error_to_h3(StreamResetErrorCode::Cancelled.to_code() as u32);
    expect_reset(now, client, server, id, &[0x40, 0x41, 0], code, 3);
}

#[test]
fn responding_on_a_peer_initiated_bidi_does_not_repeat_the_wt_header() {
    let (now, mut client, mut server) = pair(ALPN_H3, 1024);
    let drv = client.driver();
    drv.moqt = None;
    drv.pending_bi_opens.push_back(PendingBiOpen {
        request_id: RequestId(0),
        initial_bytes: Bytes::from_static(b"request"),
    });
    drv.try_open_queued_bi_streams(now);
    let id = *drv
        .reliable
        .prefixes
        .keys()
        .find(|id| id.dir() == Dir::Bi)
        .unwrap();
    client.send(now, &mut server);
    let drv = server.driver();
    drv.moqt = None;
    assert_eq!(drv.conn.streams().accept(Dir::Bi), Some(id));
    assert!(!drv.reliable.prefixes.contains_key(&id));
    drv.reset_outbound(now, id, StreamResetErrorCode::Cancelled);
    let code = wt_stream_error_to_h3(StreamResetErrorCode::Cancelled.to_code() as u32);
    expect_reset(now, server, client, id, &[], code, 0);
}
