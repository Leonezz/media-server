use client_utils::tap::{TapTransportKind, TapUnitId};
use codec_vvc::{VvcAccessUnitAssembler, VvcAnnexB};
use rtp_formats::codec::vvc::VvcRtpPayload;
use wire_codec::WireDecode;

use super::*;

fn play(now: Instant) -> RtspClientEngine {
    play_engine_with_sdp(
        now,
        "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=video\r\nt=0 0\r\n\
         m=video 0 RTP/AVP 108\r\na=rtpmap:108 H266/90000\r\n\
         a=fmtp:108 sprop-sublayer-id=5\r\na=control:track1\r\n",
    )
}

fn reordered_prefix() -> [VvcRtpPayload; 2] {
    let stream =
        VvcAnnexB::decode_exact(&include_bytes!("../../../../../codec/vvc/tests/vvenc-b.vvc")[..])
            .unwrap();
    let mut assembler = VvcAccessUnitAssembler::default();
    let mut pictures = stream
        .units()
        .iter()
        .filter_map(|r| assembler.push(r.nal.clone(), ()).unwrap());
    std::array::from_fn(|_| {
        let mut nals = pictures.next().unwrap().into_nals();
        if nals.len() == 1 {
            VvcRtpPayload::Single(nals.pop().unwrap())
        } else {
            VvcRtpPayload::Aggregation(nals)
        }
    })
}

fn lineage(tap: &MemoryTap) -> (Vec<TapUnitId>, Vec<Vec<TapUnitId>>) {
    let mut packets = Vec::new();
    let mut frames = Vec::new();
    for (_, event) in tap.snapshot() {
        match event {
            TapEvent::TransportUnit {
                id,
                kind: TapTransportKind::Rtp { .. },
                ..
            } => packets.push(id),
            TapEvent::Qos(TapQosEvent::FrameLineage {
                units,
                missing_fragments,
                ..
            }) => {
                assert_eq!(missing_fragments, 0);
                frames.push(units.into_vec());
            }
            _ => {}
        }
    }
    (packets, frames)
}

#[test]
fn consecutive_source_switches_keep_the_ordered_au_with_or_without_bye_in_one_read() {
    let [idr, _] = reordered_prefix();
    for bye in [true, false] {
        let now = Instant::now();
        let mut engine = play(now);
        let mut tap = MemoryTap::new();
        let mut wire = BytesMut::new();
        let mut append = |channel, bytes| {
            let packet = RtspInterleavedPacket::try_new(channel, bytes).unwrap();
            wire.extend_from_slice(&encode_server_msg(RtspMessage::Interleaved(packet)));
        };
        // The same sequence number and timestamp belong to three distinct
        // sources. No timer poll separates the second RTP packet and BYE.
        for ssrc in [123, 124, 125] {
            append(
                0,
                vvc_trace_packet(ssrc, 100, 21_000, true, None, idr.clone()),
            );
            if ssrc == 124 && bye {
                append(
                    1,
                    Bytes::from_static(&[
                        0x80, 201, 0, 1, 0, 0, 0, 124, 0x81, 202, 0, 2, 0, 0, 0, 124, 1, 1, b'x',
                        0, 0x81, 203, 0, 1, 0, 0, 0, 124,
                    ]),
                );
            }
        }
        engine.feed_inbound(now, &wire);
        let mut frames = Vec::new();
        let mut read = |engine: &mut RtspClientEngine, tap: &mut MemoryTap| {
            while let Some(event) = engine.step(now, tap).unwrap() {
                if let RtspClientEvent::MediaFrame(item) = event {
                    frames.push(item.frame);
                }
            }
            frames.iter().filter(|f| f.is_video_key_frame()).count()
        };
        assert_eq!(read(&mut engine, &mut tap), 2);
        assert!(engine.finish_ingest(now, &mut tap));
        assert_eq!(read(&mut engine, &mut tap), 3);
        assert!(engine.finish_ingest(now, &mut tap));
        assert_eq!(read(&mut engine, &mut tap), 3);
        assert_eq!(frames.len(), 6);
        for pair in frames.as_chunks::<2>().0 {
            assert!(pair[0].is_sequence_header() && pair[1].is_video_key_frame());
        }
        let (packets, links) = lineage(&tap);
        assert_eq!(packets.len(), 3);
        for (i, id) in packets.iter().enumerate() {
            assert_eq!(links[i * 2], [*id]);
            assert_eq!(links[i * 2 + 1], [*id]);
        }
    }
}

#[test]
fn clock_rejection_cannot_contribute_to_the_queued_picture_or_its_configuration() {
    let [idr, delta] = reordered_prefix();
    for restart in [false, true] {
        let now = Instant::now();
        let mut engine = play(now);
        let mut tap = MemoryTap::new();
        let mut send = |seq, ts, data| {
            let packet = vvc_trace_packet(123, seq, ts, true, None, data);
            engine
                .process_inbound_track_packet(now, 0, false, packet, &mut tap)
                .unwrap();
        };
        send(100, 21_000, idr.clone());
        if restart {
            // Resynchronization admits a new packet with the exact original
            // (SSRC, TS, SN) while the first IDR still awaits clock release.
            send(22_100, 24_000, idr.clone());
            send(44_100, 27_000, idr.clone());
            send(100, 21_000, idr.clone());
        } else {
            send(101, 21_000, delta.clone());
        }
        assert!(engine.finish_ingest(now, &mut tap));
        let (packets, links) = lineage(&tap);
        assert_eq!(packets.len(), if restart { 4 } else { 2 });
        assert_eq!(links.len(), packets.len());
        assert_eq!(links[0], [packets[0]]);
        for (frame, packet) in links[1..].iter().zip(&packets) {
            assert_eq!(frame, &[*packet]);
        }
    }
}

#[test]
fn in_order_au_keeps_its_prefix_until_repair_past_the_timestamp_history() {
    let now = Instant::now();
    let mut engine = play(now);
    let mut tap = MemoryTap::new();
    let nals = vtm_nals();
    let mut send = |seq, ts, marker, data| {
        let packet = vvc_trace_packet(123, seq, ts, marker, None, data);
        engine
            .process_inbound_track_packet(now, 0, false, packet, &mut tap)
            .unwrap();
    };
    send(
        100,
        9000,
        false,
        VvcRtpPayload::Aggregation(nals[..6].to_vec()),
    );
    // More than 32 recent timestamps but fewer than 64 transport slots.
    for seq in 102..142 {
        send(
            seq,
            u32::from(seq) * 3000,
            true,
            VvcRtpPayload::Aggregation(nals[..7].to_vec()),
        );
    }
    send(101, 9000, true, VvcRtpPayload::Single(nals[6].clone()));
    assert!(engine.finish_ingest(now, &mut tap));
    let (packets, links) = lineage(&tap);
    assert_eq!(packets.len(), 42);
    assert_eq!(links.len(), 42);
    assert_eq!(links[0], [packets[0], packets[41]]);
    assert_eq!(links[1], links[0]);
    for (frame, packet) in links[2..].iter().zip(&packets[1..41]) {
        assert_eq!(frame, &[*packet]);
    }
}
