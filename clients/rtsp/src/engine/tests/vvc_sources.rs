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
            loop {
                while let Some(event) = engine.step(now, tap).unwrap() {
                    if let RtspClientEvent::MediaFrame(item) = event {
                        frames.push(item.frame);
                    }
                }
                let Some(index) = engine.pending_ingest() else {
                    break;
                };
                engine.poll_ingest_track(now, index, tap).unwrap();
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

fn vvc_opus_engine(now: Instant, don: bool) -> RtspClientEngine {
    let fmtp = if don {
        "a=fmtp:108 sprop-max-don-diff=1024;sprop-depack-buf-bytes=65536\r\n"
    } else {
        ""
    };
    play_engine_with_sdp(
        now,
        &format!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=av\r\nt=0 0\r\n\
        m=video 0 RTP/AVP 108\r\na=rtpmap:108 H266/90000\r\n{fmtp}a=control:track1\r\n\
        m=audio 0 RTP/AVP 111\r\na=rtpmap:111 opus/48000/2\r\na=control:track2\r\n"
        ),
    )
}

fn opus_packet(i: u16) -> Bytes {
    use rtp_formats::{header::RtpHeaderBuilder, packet::RtpTrivialPacket};
    let header = RtpHeaderBuilder::new(111.try_into().unwrap())
        .ssrc(124)
        .sequence_number(i)
        .timestamp(u32::from(i) * 960)
        .marker(i == 0)
        .build();
    RtpTrivialPacket::new(header, Bytes::from_static(&[0xf8, 0xff, 0xfe]))
        .encode_to_bytes()
        .unwrap()
}

#[test]
fn missing_vvc_preserves_fast_start_backpressure_and_original_audio_evidence() {
    let now = Instant::now();
    let mut engine = vvc_opus_engine(now, false);
    let mut tap = MemoryTap::new();
    // Keep the first packet identities through a full audio startup prefix.
    for i in 0..40 {
        engine
            .process_inbound_track_packet(
                now + Duration::from_millis(u64::from(i) * 20),
                1,
                false,
                opus_packet(i),
                &mut tap,
            )
            .unwrap();
    }
    assert_eq!(engine.frames_received(), 1); // declaration can precede the keyframe
    let due = engine.interleave.poll_timeout().unwrap();
    assert_eq!(due, now + Duration::from_secs(1));
    engine.pause_read_idle();
    engine.poll_tracks(due, 1.0, &mut tap).unwrap();
    assert_eq!(engine.frames_received(), 1);
    engine.resume_read_idle(due);
    engine.poll_tracks(due, 1.0, &mut tap).unwrap();
    assert_eq!(engine.frames_received(), 41);
    assert!(engine.interleave.poll_timeout().is_none());
    engine
        .process_inbound_track_packet(due, 1, false, opus_packet(40), &mut tap)
        .unwrap();
    assert_eq!(engine.frames_received(), 42); // still no video, no second stall
    let (packets, evidence) = lineage(&tap);
    assert_eq!(packets.len(), 41);
    assert_eq!(evidence.len(), 42);
    let media = engine.events.iter().filter_map(|e| match e {
        RtspClientEvent::MediaFrame(f) => Some(f),
        _ => None,
    });
    for (i, f) in media.enumerate() {
        assert_eq!(f.frame_seq, i as u64);
        if i == 0 {
            assert!(f.frame.is_sequence_header());
            continue;
        }
        assert_eq!(evidence[i].as_slice(), [packets[i - 1]]);
        let at = if i == 41 {
            due
        } else {
            now + Duration::from_millis((i - 1) as u64 * 20)
        };
        assert_eq!(f.received_at, at);
    }
}

fn av_bye(id: u8) -> Bytes {
    Bytes::from(vec![
        0x80, 201, 0, 1, 0, 0, 0, id, 0x81, 202, 0, 2, 0, 0, 0, id, 1, 1, b'x', 0, 0x81, 203, 0, 1,
        0, 0, 0, id,
    ])
}

#[test]
fn only_a_validated_bye_needs_a_split_media_drain() {
    let now = Instant::now();
    let mut engine = vvc_opus_engine(now, false);
    let mut tap = MemoryTap::new();
    let packet = av_bye(123);
    // The leading RR + SDES is an ordinary complete report.
    let report = engine
        .receive_udp_datagram(now, 0, true, &packet[..20], &mut tap)
        .unwrap()
        .unwrap();
    assert!(!report.has_bye());
    engine.commit_control(now, report, &mut tap).unwrap();
    assert!(
        engine
            .receive_udp_datagram(now, 0, true, &packet[..packet.len() - 1], &mut tap)
            .unwrap()
            .is_none()
    );
    let bye = engine
        .receive_udp_datagram(now, 0, true, &packet, &mut tap)
        .unwrap()
        .unwrap();
    assert!(bye.has_bye());
    let progress = engine.track_reports()[0].progress;
    assert_eq!(progress.udp_rtcp_datagrams, 3);
    assert_eq!(progress.rtcp_packets_received, 1);
    engine.commit_control(now, bye, &mut tap).unwrap();
    assert_eq!(engine.track_reports()[0].progress.rtcp_packets_received, 2);
}

#[test]
fn matching_bye_unblocks_only_the_wait_for_the_departed_track() {
    let now = Instant::now();
    let key = VvcRtpPayload::Aggregation(vtm_nals()[..7].to_vec());
    let video = |i: u16| vvc_trace_packet(123, i, u32::from(i) * 3000, true, None, key.clone());
    for first in [0, 1] {
        let mut engine = vvc_opus_engine(now, false);
        let mut tap = MemoryTap::new();
        for (idx, packet) in [(0, video(0)), (1, opus_packet(0)), (1, opus_packet(1))] {
            engine
                .process_inbound_track_packet(now, idx, false, packet, &mut tap)
                .unwrap();
        }
        let before = engine.frames_received();
        assert!(engine.interleave.poll_timeout().is_some());
        engine
            .process_inbound_track_packet(now, first, true, av_bye(125), &mut tap)
            .unwrap();
        assert_eq!(engine.frames_received(), before);
        engine
            .process_inbound_track_packet(now, first, true, av_bye(123 + first as u8), &mut tap)
            .unwrap();
        if first == 1 {
            // Audio is ahead. Its last packet still follows video at zero.
            assert_eq!(engine.frames_received(), before);
            engine
                .process_inbound_track_packet(now, 0, false, video(1), &mut tap)
                .unwrap();
        } else {
            engine
                .process_inbound_track_packet(now, 1, false, opus_packet(2), &mut tap)
                .unwrap();
        }
        assert!(engine.interleave.poll_timeout().is_none());
        let settled = engine.frames_received();
        assert!(settled >= before + 2);
        assert!(engine.finish_ingest(now, &mut tap));
        assert_eq!(engine.frames_received(), settled);
    }
}

#[test]
fn audio_bye_preserves_an_outstanding_gap_and_dts_order() {
    let now = Instant::now();
    let mut engine = vvc_opus_engine(now, false);
    let mut tap = MemoryTap::new();
    let key = VvcRtpPayload::Aggregation(vtm_nals()[..7].to_vec());
    let video = |i: u16| vvc_trace_packet(123, i, u32::from(i) * 3000, true, None, key.clone());
    for (idx, packet) in [
        (1, opus_packet(0)),
        (0, video(0)),
        (0, video(1)),
        (0, video(2)),
        (1, opus_packet(2)),
    ] {
        engine
            .process_inbound_track_packet(now, idx, false, packet, &mut tap)
            .unwrap();
    }
    let before = engine.frames_received();
    let due = engine.poll_timeout().unwrap();
    assert!(due < engine.interleave.poll_timeout().unwrap());
    engine
        .process_inbound_track_packet(now, 1, true, av_bye(124), &mut tap)
        .unwrap();
    assert_eq!(engine.frames_received(), before);
    engine.poll_tracks(due, 1.0, &mut tap).unwrap();
    assert!(engine.interleave.poll_timeout().is_none());
    let dts: Vec<_> = engine
        .events
        .iter()
        .filter_map(|event| match event {
            RtspClientEvent::MediaFrame(f) if !f.frame.is_sequence_header() => {
                Some((f.frame.is_video(), f.frame.get_decode_timestamp_ms()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        dts,
        [(true, 0), (false, 0), (true, 33), (false, 40), (true, 66)]
    );
}

#[test]
fn av_queue_keeps_source_and_configuration_on_reused_vvc_packet_keys() {
    let now = Instant::now();
    let mut engine = vvc_opus_engine(now, false);
    let mut tap = MemoryTap::new();
    let key = VvcRtpPayload::Aggregation(vtm_nals()[..7].to_vec());
    let video =
        |ssrc, i: u16| vvc_trace_packet(ssrc, i, u32::from(i) * 3000, true, None, key.clone());
    for (idx, rtcp, packet) in [
        (0, false, video(123, 0)),
        (1, false, opus_packet(0)),
        (0, false, video(123, 1)),
        (0, true, av_bye(123)),
        (0, false, video(125, 1)),
    ] {
        engine
            .process_inbound_track_packet(now, idx, rtcp, packet, &mut tap)
            .unwrap();
    }
    assert!(engine.interleave.poll_timeout().is_some());
    assert!(engine.finish_ingest(now, &mut tap));
    assert!(engine.finish_ingest(now, &mut tap));
    let (packets, evidence) = lineage(&tap);
    let delivered: Vec<_> = engine
        .events
        .iter()
        .filter_map(|e| match e {
            RtspClientEvent::MediaFrame(f) if f.frame.is_video() => Some((
                f.frame.is_sequence_header(),
                evidence[f.frame_seq as usize].as_slice(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(packets.len(), 4);
    let [a, b, c] = [&packets[0..1], &packets[2..3], &packets[3..4]];
    assert_eq!(
        delivered,
        [(true, a), (false, a), (false, b), (true, c), (false, c)]
    );
}

#[test]
fn explicit_teardown_discards_the_wait_without_assigning_a_frame_sequence() {
    let now = Instant::now();
    let mut engine = vvc_opus_engine(now, false);
    let mut tap = MemoryTap::new();
    engine
        .process_inbound_track_packet(now, 1, false, opus_packet(0), &mut tap)
        .unwrap();
    assert!(engine.interleave.poll_timeout().is_some());
    let before = engine.frames_received();
    engine.initiate_teardown(now, &mut tap).unwrap();
    engine.initiate_teardown(now, &mut tap).unwrap();
    assert!(engine.interleave.poll_timeout().is_none());
    assert_eq!(engine.frames_received(), before);
    assert_eq!(lineage(&tap).1.len() as u64, before);
    assert_eq!(engine.tap_seq.frame_cursor(), before);
}

#[test]
fn vvc_bye_and_repeated_eof_keep_audio_behind_unfinished_don_batches() {
    let now = Instant::now();
    let mut engine = vvc_opus_engine(now, true);
    let mut tap = MemoryTap::new();
    let key = VvcRtpPayload::Aggregation(vtm_nals()[..7].to_vec());
    for i in 0..70 {
        let packet = vvc_trace_packet(123, i, u32::from(i) * 3000, true, Some(i * 7), key.clone());
        engine
            .process_inbound_track_packet(now, 0, false, packet, &mut tap)
            .unwrap();
    }
    for i in 0..120 {
        engine
            .process_inbound_track_packet(now, 1, false, opus_packet(i), &mut tap)
            .unwrap();
    }
    engine
        .process_inbound_track_packet(now, 1, true, av_bye(124), &mut tap)
        .unwrap();
    engine
        .process_inbound_track_packet(now, 0, true, av_bye(123), &mut tap)
        .unwrap();
    assert!(engine.interleave.poll_timeout().is_some());
    assert!(!engine.finish_ingest(now, &mut tap));
    assert!(engine.interleave.poll_timeout().is_some());
    assert!(engine.finish_ingest(now, &mut tap));
    assert!(engine.finish_ingest(now, &mut tap));
    assert!(engine.interleave.poll_timeout().is_none());
    let mut delivered = [0; 2];
    let mut last = 0;
    for event in &engine.events {
        if let RtspClientEvent::MediaFrame(f) = event
            && !f.frame.is_sequence_header()
        {
            let dts = f.frame.get_decode_timestamp_ns();
            assert!(dts >= last, "DTS {dts} after {last}");
            last = dts;
            delivered[usize::from(f.frame.is_video())] += 1;
        }
    }
    assert_eq!(delivered, [120, 70]);
}

#[test]
fn rtcp_translates_vvc_and_opus_before_dts_interleave_and_lineage_delivery() {
    use client_utils::sink::RtpSync;
    let now = Instant::now();
    let mut play = SyncPlayback {
        engine: vvc_opus_engine(now, false),
        now,
        ntp_seconds: 10,
        sequence: [0; 2],
    };
    play.engine.start_playout();
    play.report(0, 123, 0, "av", false);
    play.report(1, 124, 6_000, "av", false);
    let mut tap = MemoryTap::new();
    let key = VvcRtpPayload::Aggregation(vtm_nals()[..7].to_vec());
    let video = vvc_trace_packet(123, 0, 0, true, None, key);
    for (index, packet) in [(0, video), (1, opus_packet(0))] {
        play.engine
            .process_inbound_track_packet(now, index, false, packet, &mut tap)
            .unwrap();
    }
    assert_eq!(
        play.engine.playout.sync(),
        Some(RtpSync::Aligned {
            audio_minus_video_ns: -125_000_000
        })
    );
    assert!(play.engine.finish_ingest(now, &mut tap));
    assert_eq!(play.samples(), [(false, 0), (true, 125_000_000)]);
    let (packets, evidence) = lineage(&tap);
    assert_eq!(packets.len(), 2);
    let samples: Vec<_> = play
        .engine
        .events
        .iter()
        .filter_map(|event| match event {
            RtspClientEvent::MediaFrame(f) if !f.frame.is_sequence_header() => {
                Some(evidence[f.frame_seq as usize].as_slice())
            }
            _ => None,
        })
        .collect();
    assert_eq!(samples, [&packets[1..], &packets[..1]]);
}
