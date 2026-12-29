use std::{io::Write, time::Instant};

use analyzer_inputs::{
    AnalysisSession, DecoderParameters, FrameId, FrameKind, PacketId, ParameterActivation,
    ParameterDeclaration, RtpParameterSource, RtpRecordKind,
};
use client_utils::{
    sink::SequencedMediaFrame,
    tap::{
        RtpWireTransport, TapDir, TapEvent, TapFrameSource, TapQosEvent, TapRtpParameter,
        TapRtpVideoRecord, TapRtpVideoSource, TapTransportKind, TapUnitId,
    },
};
use tokio_util::bytes::Bytes;
use wire_codec::nalu::split_annexb_nalus;

use super::{capture_interleaved, whep::h264_config_and_idr};
use crate::accumulator::LiveSessionAccumulator;

const AVC: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=rtp\r\nt=0 0\r\na=control:*\r\n\
    m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1\r\na=control:v\r\n";
const HEVC: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=rtp\r\nt=0 0\r\na=control:*\r\n\
    m=video 0 RTP/AVP 96\r\na=rtpmap:96 H265/90000\r\na=control:v\r\n";
const SPS: &[u8] = &[0x67, 0x42, 0, 0x1e, 0xda, 5, 7, 0xe4];
const PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
const IDR: &[u8] = &[0x65, 0xb8, 0x4a, 0x80];

fn send(socket: &mut std::net::TcpStream, ssrc: u32, seq: u16, ts: u32, marker: bool, nal: &[u8]) {
    let len = u16::try_from(12 + nal.len()).unwrap();
    socket.write_all(&[b'$', 0]).unwrap();
    socket.write_all(&len.to_be_bytes()).unwrap();
    socket
        .write_all(&[0x80, if marker { 0xe0 } else { 0x60 }])
        .unwrap();
    socket.write_all(&seq.to_be_bytes()).unwrap();
    socket.write_all(&ts.to_be_bytes()).unwrap();
    socket.write_all(&ssrc.to_be_bytes()).unwrap();
    socket.write_all(nal).unwrap();
}

fn activation(session: &AnalysisSession, id: usize) -> ParameterActivation {
    let frame = &session.frames[id];
    let slice = *frame.sub_units.last().unwrap();
    *session.parameter_activation(slice).unwrap_or_else(|| {
        panic!(
            "missing activation at {id}: {:?}",
            session.reference_error(frame.id)
        )
    })
}

// Interleaved RTCP feedback can be captured between any two datagrams.
fn rtp_packets(session: &AnalysisSession) -> Vec<PacketId> {
    session
        .packets
        .iter()
        .filter(|packet| packet.inspect_target == analyzer_inputs::targets::RTP_PACKET)
        .map(|packet| packet.id)
        .collect()
}

fn check_source(session: &AnalysisSession, owner: ParameterDeclaration, nal: usize, seqs: &[u32]) {
    let Some(RtpParameterSource::Packets {
        packet_nal,
        packets,
        incomplete: false,
    }) = session.rtp_parameter_source(owner)
    else {
        panic!("missing declaration source {owner:?}")
    };
    assert_eq!(*packet_nal, nal);
    let actual: Vec<_> = packets
        .iter()
        .map(|id| {
            let packet = session.packet(*id).unwrap();
            assert!(packet.all_frame_ids().any(|frame| frame == owner.frame));
            packet.seq.unwrap()
        })
        .collect();
    assert_eq!(actual, seqs);
}

#[test]
fn rtsp_avc_parameter_packets_do_not_follow_the_trigger_or_the_replaced_ssrc() {
    let session = capture_interleaved(AVC, 1, |socket| {
        send(socket, 7, 1, 100, true, SPS);
        send(socket, 7, 2, 200, true, PPS);
        send(socket, 7, 3, 300, true, IDR);
        // Repeat every media identity on another SSRC with different
        // packetization. Both declarations and picture share one STAP-A.
        let stap = [&[0x78, 0, 4][..], PPS, &[0, 8], SPS, &[0, 4], IDR].concat();
        send(socket, 8, 3, 300, true, &stap);
        send(socket, 8, 4, 400, true, IDR);
    });
    assert_eq!(session.frames.len(), 5);
    let first = activation(&session, 1);
    let second = activation(&session, 3);
    assert_eq!(activation(&session, 4), second);
    let rtp = rtp_packets(&session);
    assert_eq!(session.frames[0].packet_ids, [rtp[0], rtp[1]]);
    assert_eq!(session.frames[1].packet_ids, [rtp[2]]);
    assert_eq!(session.frames[2].packet_ids, [rtp[3]]);
    assert_eq!(session.frames[3].packet_ids, [rtp[3]]);
    assert_eq!(
        session
            .packet(rtp[3])
            .unwrap()
            .all_frame_ids()
            .collect::<Vec<_>>(),
        [FrameId(2), FrameId(3)]
    );
    for owner in [first.sps.unwrap(), first.pps.unwrap()] {
        assert_eq!(owner.frame, FrameId(0));
        assert_eq!(session.parameter_users(owner).unwrap().len(), 1);
    }
    for owner in [second.sps.unwrap(), second.pps.unwrap()] {
        assert_eq!(owner.frame, FrameId(2));
        assert_eq!(session.parameter_users(owner).unwrap().len(), 2);
    }
    check_source(&session, first.sps.unwrap(), 0, &[1]);
    check_source(&session, first.pps.unwrap(), 0, &[2]);
    check_source(&session, second.sps.unwrap(), 1, &[3]);
    check_source(&session, second.pps.unwrap(), 0, &[3]);
    assert!(
        session.parameter_coverage().is_complete(),
        "{:?}",
        session.parameter_coverage()
    );
}

#[test]
fn rtsp_avc_tail_changes_the_next_picture_and_keeps_its_original_aggregate_position() {
    let session = capture_interleaved(AVC, 1, |socket| {
        use codec_h264::{nalu::NalUnit, pps::Pps, sps::chroma_format_idc::ChromaFormatIdc};
        use wire_codec::{WireDecode, WireEncode};

        // Consecutive libx264 IDR and P slice headers, POC 0 and 6.
        let sps = &[
            0x67, 0x64, 0, 0x0a, 0xac, 0xd3, 8, 0x36, 0xc0, 0x44, 0, 0, 3, 0, 4, 0, 0, 3, 0, 0xc8,
            0x3c, 0x48, 0x94, 0xe0,
        ];
        let pps = &[0x68, 0xea, 0xa3, 0xcb, 0x22, 0xc0];
        let idr = &[0x65, 0x88, 0x84, 0x00, 0xcf, 0xcc];
        send(socket, 7, 1, 100, true, sps);
        send(socket, 7, 2, 200, true, pps);
        send(socket, 7, 3, 300, true, idr);
        let nal = NalUnit::decode_exact(pps.as_slice()).unwrap();
        let mut changed = Pps::try_from((ChromaFormatIdc::Chroma420, &nal)).unwrap();
        changed.pic_init_qp_minus26 += 1;
        let changed = changed.try_to_nalu().unwrap().encode_to_bytes().unwrap();
        let mut stap = vec![0x78, 0, 6, 0x41, 0x9a, 0x26, 0xc8, 0x4b, 0xff];
        stap.extend_from_slice(&u16::try_from(changed.len()).unwrap().to_be_bytes());
        stap.extend_from_slice(&changed);
        send(socket, 7, 4, 400, true, &stap);
        send(socket, 7, 5, 500, true, idr);
    });
    let first = activation(&session, 1);
    let p = session.frames[2].sub_units[0];
    assert_eq!(
        session.parameter_activation(p),
        Some(&first),
        "{:?}",
        session.reference_error(FrameId(2))
    );
    let next = activation(&session, 4);
    let owner = next.pps.unwrap();
    assert_eq!(owner.frame, FrameId(2));
    assert_eq!(owner.unit, Some(session.frames[2].sub_units[1]));
    assert_eq!(next.sps, first.sps);
    check_source(&session, owner, 1, &[4]);
    let rtp = rtp_packets(&session);
    assert_eq!(session.frames[3].packet_ids, [rtp[0], rtp[3]]);
    assert!(
        session.parameter_coverage().is_complete(),
        "{:?}",
        session.parameter_coverage()
    );
}

#[test]
fn rtsp_hevc_configuration_joins_standalone_fu_and_aggregate_sources() {
    let units = split_annexb_nalus(Bytes::from_static(include_bytes!(
        "../../../decode/tests/translation.h265"
    )));
    let session = capture_interleaved(HEVC, 1, move |socket| {
        send(socket, 7, 1, 100, true, &units[0]);
        let sps = &units[1];
        send(
            socket,
            7,
            2,
            200,
            false,
            &[&[0x62, 1, 0xa1][..], &sps[2..11]].concat(),
        );
        send(
            socket,
            7,
            3,
            200,
            true,
            &[&[0x62, 1, 0x61][..], &sps[11..]].concat(),
        );
        let mut ap = vec![0x60, 1];
        for unit in &units[2..4] {
            ap.extend_from_slice(&u16::try_from(unit.len()).unwrap().to_be_bytes());
            ap.extend_from_slice(unit);
        }
        send(socket, 7, 4, 300, true, &ap);
        send(socket, 7, 5, 400, true, &units[4]);
    });
    assert_eq!(session.frames.len(), 3);
    assert_eq!(session.frames[0].kind, FrameKind::Config);
    let owner = activation(&session, 1);
    check_source(&session, owner.vps.unwrap(), 0, &[1]);
    check_source(&session, owner.sps.unwrap(), 0, &[2, 3]);
    check_source(&session, owner.pps.unwrap(), 0, &[4]);
    assert_eq!(activation(&session, 2), owner);
    assert_eq!(session.frames[1].packet_ids, [rtp_packets(&session)[3]]);
    assert_eq!(
        session.rtp_parameter_record(FrameId(1)).unwrap().kind,
        RtpRecordKind::Picture { inserted_prefix: 3 }
    );
    assert!(
        session.parameter_coverage().is_complete(),
        "{:?}",
        session.parameter_coverage()
    );
}

#[test]
fn rtsp_negotiated_pps_keeps_its_owner_when_inband_sps_completes_the_table() {
    const PARTIAL: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=rtp\r\nt=0 0\r\na=control:*\r\n\
        m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n\
        a=fmtp:96 packetization-mode=1;sprop-parameter-sets=aM48gA==\r\na=control:v\r\n";
    let session = capture_interleaved(PARTIAL, 1, |socket| {
        send(socket, 7, 1, 100, true, SPS);
        send(socket, 7, 2, 200, true, IDR);
    });
    let chain = activation(&session, 1);
    check_source(&session, chain.sps.unwrap(), 0, &[1]);
    assert_eq!(
        session.rtp_parameter_source(chain.pps.unwrap()),
        Some(&RtpParameterSource::Negotiated)
    );
    assert_eq!(session.frames[0].packet_ids, [rtp_packets(&session)[0]]);
    assert!(session.parameter_changes(FrameId(1)).is_empty());
    assert!(session.parameter_coverage().is_complete());
}

#[test]
fn rtsp_static_sdp_owns_both_parameters_without_linking_the_first_keyframe() {
    const FULL: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=rtp\r\nt=0 0\r\na=control:*\r\n\
        m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n\
        a=fmtp:96 profile-level-id=42001e;packetization-mode=1;sprop-parameter-sets=Z0IAHtoFB+Q=,aM48gA==\r\na=control:v\r\n";
    let session = capture_interleaved(FULL, 1, |socket| {
        send(socket, 7, 1, 100, true, IDR);
        send(socket, 7, 2, 200, true, IDR);
    });
    // The adapter delivers both the negotiated record and the AVC
    // sequencer's first complete snapshot, seeded entirely from SDP.
    assert_eq!(session.frames.len(), 4);
    let chain = activation(&session, 2);
    assert_eq!(activation(&session, 3), chain);
    for owner in [chain.sps.unwrap(), chain.pps.unwrap()] {
        assert_eq!(owner.frame, FrameId(0));
        assert_eq!(
            session.rtp_parameter_source(owner),
            Some(&RtpParameterSource::Negotiated)
        );
    }
    assert_eq!(
        session.rtp_parameter_record(FrameId(0)).unwrap().kind,
        RtpRecordKind::Negotiated
    );
    assert_eq!(
        session.rtp_parameter_record(FrameId(1)).unwrap().parameters,
        [
            (0, RtpParameterSource::Negotiated),
            (1, RtpParameterSource::Negotiated)
        ]
    );
    for record in session.frames.iter().take(2) {
        assert_eq!(record.kind, FrameKind::Config);
        assert!(record.packet_ids.is_empty());
    }
    assert_eq!(session.frames[2].packet_ids, [rtp_packets(&session)[0]]);
    assert!(session.parameter_coverage().is_complete());
}

#[test]
fn rtsp_hevc_partial_prefix_is_an_inband_declaration_before_the_first_hvcc() {
    let units = split_annexb_nalus(Bytes::from_static(include_bytes!(
        "../../../decode/tests/translation.h265"
    )));
    let session = capture_interleaved(HEVC, 1, move |socket| {
        send(socket, 7, 1, 100, true, &units[0]);
        // The IRAP can carry the cached VPS before an SPS or PPS is known.
        send(socket, 7, 2, 200, true, &units[3]);
        send(socket, 7, 3, 300, true, &units[1]);
        send(socket, 7, 4, 400, true, &units[2]);
        send(socket, 7, 5, 500, true, &units[3]);
    });
    assert_eq!(session.frames.len(), 3);
    assert_eq!(session.frames[0].kind, FrameKind::VideoKey);
    assert_eq!(session.frames[1].kind, FrameKind::Config);
    let vps = session.parameter_declarations(FrameId(0)).unwrap()[0];
    check_source(&session, vps, 0, &[1]);
    let owners = activation(&session, 2);
    assert_eq!(owners.vps, Some(vps));
    check_source(&session, owners.sps.unwrap(), 0, &[3]);
    check_source(&session, owners.pps.unwrap(), 0, &[4]);
}

fn gap(socket: &mut std::net::TcpStream) {
    send(socket, 7, 1, 100, true, SPS);
    send(socket, 7, 2, 200, true, PPS);
    send(socket, 7, 3, 300, true, IDR);
    // At EOF the receiver abandons 4 and discards the ambiguous 5.
    send(socket, 7, 5, 500, true, IDR);
    send(socket, 7, 6, 600, true, IDR);
    send(socket, 7, 7, 700, true, &[0x68, 0xce, 0x0d, 0xc8]);
    send(socket, 7, 8, 800, true, IDR);
    // Signal clean EOF but let the client finish writing loss feedback.
    // Closing a socket with unread interleaved RTCP can send a TCP reset.
    socket.shutdown(std::net::Shutdown::Write).unwrap();
    std::io::copy(socket, &mut std::io::sink()).unwrap();
}

#[test]
fn rtsp_ordered_capture_stops_at_the_first_gap_even_with_later_tap_events() {
    let session = capture_interleaved(AVC, 1, gap);
    assert_eq!(session.frames.len(), 2);
    let first = activation(&session, 1);
    check_source(&session, first.sps.unwrap(), 0, &[1]);
    assert!(session.parameter_coverage().capture_incomplete);
    assert!(
        rtp_packets(&session).into_iter().skip(3).all(|id| session
            .packet(id)
            .unwrap()
            .frame_id
            .is_none())
    );
}

#[tokio::test]
async fn rtsp_live_loss_detaches_inband_owners_without_disabling_decoder_recovery() {
    use client_utils::{sink::frame_channel, tap::MemoryTap};
    use futures::StreamExt;
    use rtsp_client::client::RtspClient;

    let (url, peer) = super::interleaved_peer(AVC, 1, gap);
    let tap = MemoryTap::new();
    let (mut sink, mut frames) = frame_channel(16);
    RtspClient::default()
        .with_tap(tap.clone())
        .pull_into_sink(&url, &mut sink)
        .await
        .unwrap();
    drop(sink);
    peer.join().unwrap();
    let mut acc = LiveSessionAccumulator::new("live", analyzer_inputs::formats::RTSP);
    for (now, event) in tap.snapshot() {
        acc.push_tap_event(now, event);
    }
    while let Some(frame) = frames.next().await {
        acc.push_media_frame(frame);
    }
    let session = acc.snapshot().unwrap();
    assert_eq!(session.frames.len(), 5);
    let first = activation(&session, 1);
    let recovered = activation(&session, 2);
    assert!(recovered.sps.is_none() && recovered.pps.is_none());
    let rtp = rtp_packets(&session);
    assert_eq!(session.frames[2].packet_ids, [rtp[4]]);
    assert_eq!(
        session.parameter_users(first.sps.unwrap()).unwrap().len(),
        1
    );
    assert!(!session.frames[2].is_corrupted);
    let refreshed = activation(&session, 4);
    assert!(refreshed.sps.is_none());
    check_source(&session, refreshed.pps.unwrap(), 0, &[7]);
    assert_eq!(session.frames[3].packet_ids, [rtp[5]]);
    let record = session.rtp_parameter_record(FrameId(3)).unwrap();
    assert_eq!(record.parameters[0], (0, RtpParameterSource::BeforeGap));
    assert_eq!(record.epoch, 1);
    assert_eq!(
        session.parameter_coverage().first_unobserved_record,
        Some(FrameId(2))
    );
    assert!(!session.parameter_coverage().is_complete());
}

fn lineage(sequence: u64, source: TapRtpVideoSource, units: &[u64]) -> TapEvent {
    TapEvent::Qos(TapQosEvent::FrameLineage {
        frame_seq: sequence,
        units: units.iter().copied().map(TapUnitId).collect(),
        source: Some(TapFrameSource::RtpVideo(Box::new(source))),
        missing_fragments: 0,
        is_keyframe: false,
    })
}

fn negotiated() -> TapRtpVideoSource {
    TapRtpVideoSource {
        table: TapUnitId(40),
        epoch: 0,
        revision: 1,
        record: TapRtpVideoRecord::Negotiated,
        parameters: Vec::new(),
        omitted: false,
    }
}

#[test]
fn whep_late_fragment_completes_only_the_new_snapshot_and_never_borrows_a_duplicate() {
    let now = Instant::now();
    let mut acc = LiveSessionAccumulator::for_capture(
        "rtp",
        analyzer_inputs::protocols::WHEP,
        analyzer_core::CaptureTransport::WebRtc,
    );
    let packet = |unit, seq, is_rtx| TapEvent::TransportUnit {
        id: TapUnitId(unit),
        direction: TapDir::Rx,
        kind: TapTransportKind::Rtp {
            transport: RtpWireTransport::TcpInterleaved { channel: 0 },
            ssrc: if is_rtx { 8 } else { 7 },
            payload_type: if is_rtx { 97 } else { 96 },
            seq,
            timestamp: 100,
            marker: false,
            is_rtx,
        },
        payload: Bytes::from_static(b"same payload"),
    };
    acc.push_media_frame(SequencedMediaFrame {
        frame_seq: 0,
        received_at: now,
        frame: h264_config_and_idr().0,
    });
    let missing = acc.snapshot().unwrap();
    let id = FrameId(0);
    let declarations = missing.parameter_declarations(id).unwrap();
    let (sps, pps) = (declarations[0], declarations[1]);
    assert_eq!(
        missing.rtp_parameter_source(sps),
        Some(&RtpParameterSource::NotCaptured)
    );
    assert_eq!(missing.parameter_coverage().unobserved_parameter_records, 1);
    acc.push_tap_event(now, packet(40, 10, false));
    acc.push_tap_event(now, packet(41, 12, false));
    acc.push_tap_event(now, packet(43, 51, true));
    let source = TapRtpVideoSource {
        record: TapRtpVideoRecord::Configuration,
        parameters: vec![
            (
                0,
                TapRtpParameter::Packets {
                    packet_nal: 0,
                    units: [40, 42, 41].into_iter().map(TapUnitId).collect(),
                    incomplete: false,
                },
            ),
            (1, TapRtpParameter::Negotiated),
        ],
        ..negotiated()
    };
    acc.push_tap_event(now, lineage(0, source, &[40, 42, 41]));
    let partial = acc.snapshot().unwrap();
    assert_eq!(
        partial.rtp_parameter_source(pps),
        Some(&RtpParameterSource::Negotiated)
    );
    assert_eq!(
        partial.rtp_parameter_source(sps),
        Some(&RtpParameterSource::Packets {
            packet_nal: 0,
            packets: vec![PacketId(0), PacketId(1)],
            incomplete: true,
        })
    );
    assert_eq!(
        partial.parameter_coverage().first_unobserved_record,
        Some(id)
    );
    assert!(!partial.frames[0].is_corrupted);
    acc.push_tap_event(now, packet(42, 51, true));
    let complete = acc.snapshot().unwrap();
    check_source(&complete, sps, 0, &[10, 51, 12]);
    assert_eq!(
        complete.frames[0].packet_ids,
        [PacketId(0), PacketId(3), PacketId(1)]
    );
    assert!(complete.packets[2].frame_id.is_none());
    assert!(
        complete.parameter_coverage().is_complete(),
        "{:?}",
        complete.parameter_coverage()
    );
    assert!(
        partial
            .rtp_parameter_source(sps)
            .is_some_and(|s| !s.is_complete())
    );
    assert!(missing.rtp_parameter_record(id).is_none());
}

#[test]
fn known_repair_and_late_sdp_are_distinct_without_any_datagram_link() {
    for repair in [false, true] {
        let now = Instant::now();
        let mut acc = LiveSessionAccumulator::new("rtsp", analyzer_inputs::formats::RTSP);
        acc.push_media_frame(SequencedMediaFrame {
            frame_seq: 0,
            received_at: now,
            frame: h264_config_and_idr().0,
        });
        let missing = acc.snapshot().unwrap();
        let sps = missing.parameter_declarations(FrameId(0)).unwrap()[0];
        let mut source = negotiated();
        if repair {
            source.record = TapRtpVideoRecord::Configuration;
            source.parameters = vec![
                (0, TapRtpParameter::NoUniquePacket),
                (1, TapRtpParameter::Negotiated),
            ];
        }
        acc.push_tap_event(now, lineage(0, source, &[]));
        let known = acc.snapshot().unwrap();
        assert_eq!(
            missing.rtp_parameter_source(sps),
            Some(&RtpParameterSource::NotCaptured)
        );
        assert_eq!(
            known.rtp_parameter_source(sps),
            Some(if repair {
                &RtpParameterSource::NoUniquePacket
            } else {
                &RtpParameterSource::Negotiated
            })
        );
        assert_eq!(known.parameter_coverage().is_complete(), !repair);
        assert!(known.frames[0].packet_ids.is_empty());
        assert!(!known.frames[0].is_corrupted);
    }
}

#[test]
fn generated_prefix_keeps_decoder_fallback_if_the_configuration_was_filtered_out() {
    use codec_common::video::VideoFrameUnit;
    use codec_h264::nalu::NalUnit;
    use wire_codec::WireDecode;

    let now = Instant::now();
    let mut acc = LiveSessionAccumulator::new("rtsp", analyzer_inputs::formats::RTSP);
    let (_, mut frame) = h264_config_and_idr();
    let media_core::MediaFrame::Video { payload, .. } = &mut frame else {
        unreachable!()
    };
    *payload = VideoFrameUnit::H264 {
        nal_units: [SPS, PPS, IDR]
            .into_iter()
            .map(|n| NalUnit::decode_exact(n).unwrap())
            .collect(),
    };
    let picture = TapRtpVideoSource {
        record: TapRtpVideoRecord::Picture { inserted_prefix: 2 },
        ..negotiated()
    };
    acc.push_tap_event(now, lineage(1, picture, &[]));
    acc.push_media_frame(SequencedMediaFrame {
        frame_seq: 1,
        received_at: now,
        frame,
    });
    let session = acc.snapshot().unwrap();
    let selected = activation(&session, 0);
    for owner in [selected.sps.unwrap(), selected.pps.unwrap()] {
        assert_eq!(
            session.rtp_parameter_source(owner),
            Some(&RtpParameterSource::NotCaptured)
        );
    }
    assert_eq!(
        session.parameter_coverage().first_unobserved_record,
        Some(FrameId(0))
    );
    assert!(!session.frames[0].is_corrupted);
}
