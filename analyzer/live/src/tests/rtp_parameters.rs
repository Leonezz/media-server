use std::time::Instant;

use analyzer_inputs::{
    AnalysisSession, DecoderParameters, FrameId, FrameKind, PacketId, ParameterActivation,
    ParameterDeclaration, RtpParameterDelivery, RtpParameterSource, RtpRecordKind,
};
use client_utils::{
    sink::{SequencedMediaFrame, SessionOptions},
    tap::{
        MemoryTap, RtpWireTransport, TapDir, TapEvent, TapFrameSource, TapQosEvent,
        TapRtpParameter, TapRtpVideoRecord, TapRtpVideoSource, TapTransportKind, TapUnitId,
    },
};
use tokio_util::bytes::Bytes;
use wire_codec::nalu::split_annexb_nalus;

use super::{
    capture_interleaved,
    rtsp_fixture::{AVC, FULL, IDR, PPS, SPS, gap, send},
    whep::h264_config_and_idr,
};
use crate::accumulator::LiveSessionAccumulator;

const HEVC: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=rtp\r\nt=0 0\r\na=control:*\r\n\
    m=video 0 RTP/AVP 96\r\na=rtpmap:96 H265/90000\r\na=control:v\r\n";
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
fn an_unconfigured_replacement_ssrc_cannot_use_the_previous_readers_configuration() {
    let session = capture_interleaved(AVC, 1, |socket| {
        send(socket, 7, 1, 100, true, SPS);
        send(socket, 7, 2, 200, true, PPS);
        send(socket, 7, 3, 300, true, IDR);
        send(socket, 8, 3, 300, true, IDR);
    });
    assert_eq!(session.frames.len(), 3);
    let first = session
        .presentation()
        .sample_for_record(FrameId(1))
        .unwrap();
    let next = session
        .presentation()
        .sample_for_record(FrameId(2))
        .unwrap();
    assert!(first.configuration.is_some());
    assert!(next.configuration.is_none());
    assert!(session.avc_decoder_parameters(next.record).is_none());
    assert!(
        session
            .parameter_activation(session.frames[2].sub_units[0])
            .is_none()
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

fn stap(nals: &[&[u8]]) -> Vec<u8> {
    let mut packet = vec![0x78];
    for nal in nals {
        packet.extend_from_slice(&u16::try_from(nal.len()).unwrap().to_be_bytes());
        packet.extend_from_slice(nal);
    }
    packet
}

#[test]
fn rtsp_distinguishes_reinstallation_from_repetition_with_or_without_publication() {
    for history in [false, true] {
        for publish in [false, true] {
            let session = capture_interleaved(AVC, 1, move |socket| {
                send(socket, 7, 1, 100, true, SPS);
                send(socket, 7, 2, 200, true, PPS);
                send(socket, 7, 3, 300, true, IDR);
                let mut intermediate = SPS.to_vec();
                if history {
                    intermediate[3] += 1;
                }
                let mut nals = vec![intermediate.as_slice(), SPS];
                if publish {
                    nals.push(&[0x68, 0xce, 0x0d, 0xc8]);
                }
                nals.push(IDR);
                send(socket, 7, 4, 400, true, &stap(&nals));
            });
            assert_eq!(session.frames.len(), 3 + usize::from(publish));
            let first = activation(&session, 1).sps.unwrap();
            let last = activation(&session, session.frames.len() - 1).sps.unwrap();
            let batch = session.rtp_parameter_record(FrameId(2)).unwrap();
            assert_eq!(batch.commits.start, 2);
            assert_eq!(batch.commits.end, 4 + u64::from(publish));
            assert_eq!(
                batch.binding,
                2 + 2 * u64::from(history) + u64::from(publish)
            );
            let installations = session
                .parameter_declarations(FrameId(2))
                .map_or(0, |v| v.len());
            assert_eq!(
                installations,
                2 * usize::from(history) + usize::from(publish)
            );
            assert_eq!(first != last, history);
            assert_eq!(
                session.parameter_users(first).unwrap().len(),
                if history { 1 } else { 2 }
            );
            if history {
                check_source(&session, last, 1, &[4]);
            } else {
                check_source(&session, last, 0, &[1]);
            }
            assert!(session.parameter_coverage().is_complete());
        }
    }
}

#[test]
fn rtsp_processes_a_reverse_order_tail_without_rebinding_the_current_picture() {
    use codec_h264::{
        nalu::NalUnit,
        pps::Pps,
        sps::{Sps, chroma_format_idc::ChromaFormatIdc},
    };
    use wire_codec::{WireDecode, WireEncode};

    let session = capture_interleaved(AVC, 1, |socket| {
        let avc = split_annexb_nalus(Bytes::from_static(include_bytes!(
            "../../../decode/tests/avc_cavlc.h264"
        )));
        let mut sps = Sps::try_from(&NalUnit::decode_exact(avc[0].clone()).unwrap()).unwrap();
        let mut pps = Pps::try_from((
            ChromaFormatIdc::Chroma420,
            &NalUnit::decode_exact(avc[1].clone()).unwrap(),
        ))
        .unwrap();
        sps.seq_parameter_set_id = 1;
        pps.seq_parameter_set_id = 1;
        let other_sps = sps.try_to_nalu().unwrap().encode_to_bytes().unwrap();
        let other_pps = pps.try_to_nalu().unwrap().encode_to_bytes().unwrap();
        send(socket, 7, 1, 100, true, &stap(&[&avc[0], &avc[1], &avc[2]]));
        send(
            socket,
            7,
            2,
            200,
            true,
            &stap(&[&avc[3], &other_pps, &other_sps]),
        );
        send(socket, 7, 3, 300, true, &avc[2]);
    });
    assert_eq!(session.frames.len(), 5);
    let before = activation(&session, 1);
    let tail = &session.frames[2];
    assert_eq!(
        session.parameter_activation(tail.sub_units[0]),
        Some(&before)
    );
    let after = activation(&session, 4);
    assert_eq!(after.sps.unwrap().id, 1);
    assert_eq!(after.sps.unwrap().unit, Some(tail.sub_units[2]));
    assert_eq!(after.pps.unwrap().unit, Some(tail.sub_units[1]));
    check_source(&session, after.sps.unwrap(), 2, &[2]);
    check_source(&session, after.pps.unwrap(), 1, &[2]);
    assert_eq!(
        session
            .rtp_parameter_record(FrameId(3))
            .unwrap()
            .selected_after,
        Some(0)
    );
    assert!(session.parameter_coverage().is_complete());
}

#[test]
fn rtsp_identical_idr_bytes_decode_identically_after_a_transient_pps() {
    use analyzer_decode::{DecodeState, VideoDecoder};
    use codec_h264::{nalu::NalUnit, pps::Pps, sps::chroma_format_idc::ChromaFormatIdc};
    use wire_codec::{WireDecode, WireEncode};

    let decode = |replace: bool| {
        let session = capture_interleaved(AVC, 1, move |socket| {
            let units = split_annexb_nalus(Bytes::from_static(include_bytes!(
                "../../../decode/tests/avc_cavlc.h264"
            )));
            let [sps, pps, idr, p, sps2, pps2, a, b] = units.as_slice() else {
                panic!("unexpected AVC fixture")
            };
            assert_eq!((sps, pps), (sps2, pps2));
            let mut tail = Pps::try_from((
                ChromaFormatIdc::Chroma420,
                &NalUnit::decode_exact(pps.clone()).unwrap(),
            ))
            .unwrap();
            if replace {
                tail.pic_init_qp_minus26 += 6;
            }
            let tail = tail.try_to_nalu().unwrap().encode_to_bytes().unwrap();
            send(socket, 7, 1, 100, true, sps);
            send(socket, 7, 2, 200, true, pps);
            send(socket, 7, 3, 300, true, idr);
            send(socket, 7, 4, 400, true, &stap(&[p, &tail]));
            send(socket, 7, 5, 500, true, pps);
            send(socket, 7, 6, 600, true, &stap(&[a, b]));
        });
        assert_eq!(session.frames.len(), 4);
        let id = FrameId(3);
        let units: Vec<_> = analyzer_inputs::avc_units(&session, id)
            .unwrap()
            .map(|n| n.unwrap().bytes)
            .collect();
        let selected = session
            .avc_decoder_parameters(id)
            .unwrap()
            .decoder_ebsp(0)
            .unwrap();
        assert_eq!(selected.1, &units[1][1..]);
        let owner = activation(&session, 3).pps.unwrap();
        let Some(RtpParameterSource::Packets { packets, .. }) = session.rtp_parameter_source(owner)
        else {
            panic!("missing PPS source")
        };
        assert_eq!(
            packets,
            &[rtp_packets(&session)[if replace { 4 } else { 1 }]]
        );
        let DecodeState::Ready(frame) = analyzer_decode::playback()
            .video()
            .decode_frame(&session, id)
        else {
            panic!("keyframe did not decode")
        };
        (units, frame.planes)
    };
    let (before, original) = decode(false);
    let (after, restored) = decode(true);
    assert_eq!(before, after);
    let (original, restored) = (original.as_u8().unwrap(), restored.as_u8().unwrap());
    assert_eq!(original.len(), restored.len());
    assert_eq!(
        original
            .iter()
            .zip(restored)
            .filter(|(a, b)| a != b)
            .count(),
        0
    );
}

#[test]
fn rtsp_picture_uses_the_last_accepted_prefix_despite_a_newer_incompatible_sps() {
    for separate in [false, true] {
        let session = capture_interleaved(AVC, 1, move |socket| {
            let avc = split_annexb_nalus(Bytes::from_static(include_bytes!(
                "../../../decode/tests/avc_cavlc.h264"
            )));
            let other = split_annexb_nalus(Bytes::from_static(include_bytes!(
                "../../../../codec/h264/tests/fixtures/422-cavlc.264"
            )));
            let (a, pps, idr) = (&avc[0], &avc[1], &avc[2]);
            let mut b = a.to_vec();
            b[3] += 1;
            send(socket, 7, 1, 100, true, &stap(&[a, pps, idr]));
            if separate {
                // B formed a complete decoder record before C arrived.
                send(socket, 7, 2, 200, true, &b);
                send(socket, 7, 3, 300, true, &stap(&[&other[0], idr]));
            } else {
                // B never became active. C cannot use the existing 4:2:0 PPS.
                send(socket, 7, 2, 200, true, &stap(&[&b, &other[0], idr]));
            }
        });
        let first = activation(&session, 1);
        let id = session.frames.len() - 1;
        let picture = activation(&session, id);
        assert_eq!(picture.pps, first.pps);
        assert_eq!(picture.sps == first.sps, !separate);
        let active = picture.sps.unwrap();
        assert_eq!(active.frame, if separate { FrameId(2) } else { FrameId(0) });
        check_source(&session, active, 0, &[if separate { 2 } else { 1 }]);
        let record = session.rtp_parameter_record(FrameId(2)).unwrap();
        assert_eq!(record.binding, if separate { 3 } else { 2 });
        assert_eq!(record.selected_after, separate.then_some(1));
        assert_eq!(record.changes.last().unwrap().version, 4);
        assert!(session.parameter_coverage().is_complete());
    }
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
        RtpRecordKind::Picture {
            inserted_prefix: 3,
            incomplete: false
        }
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

#[test]
fn rtsp_ordered_capture_stops_at_the_first_gap_even_with_later_tap_events() {
    let session = capture_interleaved(AVC, 1, gap);
    assert_eq!(
        session.summary.live_source.unwrap().delivery,
        crate::CaptureDelivery::Ordered
    );
    assert!(
        session
            .transport
            .iter()
            .all(|event| session.queries().live_queue_decision(event.id).is_none())
    );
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

async fn receive_rtp(
    session: SessionOptions,
    send_packets: impl FnOnce(&mut std::net::TcpStream) + Send + 'static,
) -> (MemoryTap, Vec<SequencedMediaFrame>) {
    use client_utils::sink::frame_channel;
    use futures::StreamExt;
    use rtsp_client::client::{RtspClient, RtspClientConfig};

    let (url, peer) = super::interleaved_peer(AVC, 1, send_packets);
    let tap = MemoryTap::new();
    let (mut sink, frames) = frame_channel(16);
    RtspClient::new(RtspClientConfig {
        session,
        ..Default::default()
    })
    .with_tap(tap.clone())
    .pull_into_sink(&url, &mut sink)
    .await
    .unwrap();
    drop(sink);
    peer.join().unwrap();
    (tap, frames.collect().await)
}

async fn live_session(
    mut acc: LiveSessionAccumulator,
    send_packets: impl FnOnce(&mut std::net::TcpStream) + Send + 'static,
    mut observe: impl FnMut(&mut TapEvent),
) -> AnalysisSession {
    let (tap, frames) = receive_rtp(Default::default(), send_packets).await;
    for (now, mut event) in tap.snapshot() {
        observe(&mut event);
        acc.push_tap_event(now, event);
    }
    for frame in frames {
        acc.push_media_frame(frame);
    }
    acc.snapshot().unwrap()
}

#[tokio::test]
async fn rtp_publication_keeps_an_unchanged_sps_owner_in_both_capture_profiles() {
    // Feed the same receiver decisions to both indexers. A changed PPS
    // republishes the SPS bytes but never reinstalls that declaration.
    for acc in [
        LiveSessionAccumulator::new("rtsp", analyzer_inputs::formats::RTSP),
        LiveSessionAccumulator::for_capture(
            "whep",
            analyzer_inputs::protocols::WHEP,
            analyzer_core::CaptureTransport::WebRtc,
            analyzer_core::CaptureDelivery::Live,
        ),
    ] {
        let session = live_session(
            acc,
            |socket| {
                send(socket, 7, 1, 100, true, &stap(&[SPS, PPS, IDR]));
                send(
                    socket,
                    7,
                    2,
                    200,
                    true,
                    &stap(&[SPS, &[0x68, 0xce, 0x0d, 0xc8], IDR]),
                );
            },
            |_| {},
        )
        .await;
        assert_eq!(session.frames.len(), 4);
        let first = activation(&session, 1);
        let next = activation(&session, 3);
        assert_eq!(next.sps, first.sps);
        assert_ne!(next.pps, first.pps);
        check_source(&session, next.sps.unwrap(), 0, &[1]);
        check_source(&session, next.pps.unwrap(), 1, &[2]);
        assert_eq!(
            session.parameter_users(first.sps.unwrap()).unwrap().len(),
            2
        );
        assert!(session.parameter_coverage().is_complete());
    }
}

#[tokio::test]
async fn rtsp_clipped_selection_loses_only_the_unproven_owners() {
    let session = live_session(
        LiveSessionAccumulator::new("live", analyzer_inputs::formats::RTSP),
        |socket| {
            send(socket, 7, 1, 100, true, &stap(&[SPS, PPS, IDR]));
            let mut b = SPS.to_vec();
            b[3] += 1;
            send(socket, 7, 2, 200, true, &stap(&[&b, SPS, IDR]));
        },
        |event| {
            if let TapEvent::Qos(TapQosEvent::FrameLineage {
                source: Some(TapFrameSource::RtpVideo(source)),
                ..
            }) = event
                && source.commits == (2..4)
            {
                // Exercise the receiver's prefix clipping contract with a small log.
                source.changes.truncate(1);
                source.omitted = true;
            }
        },
    )
    .await;
    let id = FrameId(2);
    let last = session.rtp_parameter_record(id).unwrap();
    assert_eq!(last.selected_after, Some(2));
    assert_eq!(last.changes.len(), 1);
    let installed = session.parameter_declarations(id).unwrap()[0];
    assert!(installed.unit.is_none());
    assert!(
        session
            .rtp_parameter_source(installed)
            .unwrap()
            .is_complete()
    );
    let chain = activation(&session, 2);
    assert!(chain.sps.is_none() && chain.pps.is_none());
    let bytes = session
        .avc_decoder_parameters(id)
        .unwrap()
        .decoder_ebsp(0)
        .unwrap();
    assert_eq!(bytes, (&SPS[1..], &PPS[1..]));
    assert_eq!(
        session.parameter_coverage().first_unobserved_record,
        Some(id)
    );
    assert!(!session.frames[2].is_corrupted);
}

#[tokio::test]
async fn rtsp_live_loss_detaches_inband_owners_without_disabling_decoder_recovery() {
    let session = live_session(
        LiveSessionAccumulator::new("live", analyzer_inputs::formats::RTSP),
        gap,
        |_| {},
    )
    .await;
    assert_live_recovery(&session);
}

#[test]
fn explicit_live_capture_drives_recovery_and_indexes_queue_decisions() {
    let (url, server) = super::interleaved_peer(AVC, 1, gap);
    let capture = crate::LiveCaptureHandle::start_with_options(
        url,
        crate::CaptureOptions {
            delivery: crate::CaptureDelivery::Live,
            ..Default::default()
        },
    )
    .unwrap();
    super::wait_for_eof(&capture);
    server.join().unwrap();
    let session = capture.snapshot().unwrap();
    assert_eq!(
        session.summary.live_source.unwrap().delivery,
        crate::CaptureDelivery::Live
    );
    assert!(!session.parameter_coverage().capture_incomplete);
    let queries = session.queries();
    let mut linked = 0;
    for row in &session.transport {
        if let Some(decision) = queries.live_queue_decision(row.id) {
            for seq in decision.related_frames() {
                assert!(
                    queries
                        .live_queue_events(seq)
                        .unwrap()
                        .iter()
                        .any(|&id| id == row.id)
                );
                linked += 1;
            }
        }
    }
    assert!(linked > 0);
    assert_live_recovery(&session);
}

fn assert_live_recovery(session: &AnalysisSession) {
    assert_eq!(session.frames.len(), 5);
    let first = activation(session, 1);
    let recovered = activation(session, 2);
    assert!(recovered.sps.is_none() && recovered.pps.is_none());
    let rtp = rtp_packets(session);
    assert_eq!(session.frames[2].packet_ids, [rtp[4]]);
    assert_eq!(
        session.parameter_users(first.sps.unwrap()).unwrap().len(),
        1
    );
    assert!(!session.frames[2].is_corrupted);
    let refreshed = activation(session, 4);
    assert!(refreshed.sps.is_none());
    check_source(session, refreshed.pps.unwrap(), 0, &[7]);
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
        binding: 0,
        commits: 0..0,
        selected_after: None,
        changes: Vec::new(),
        record: TapRtpVideoRecord::Negotiated,
        parameters: Vec::new(),
        omitted: false,
    }
}

#[test]
fn whep_late_fragment_completes_only_the_new_snapshot_and_never_borrows_a_duplicate() {
    use codec_common::video::ParameterCommit;
    use codec_common::video::{ParameterEffect, ParameterKey, ParameterKind, ParameterPhase};

    let now = Instant::now();
    let mut acc = LiveSessionAccumulator::for_capture(
        "rtp",
        analyzer_inputs::protocols::WHEP,
        analyzer_core::CaptureTransport::WebRtc,
        analyzer_core::CaptureDelivery::Ordered,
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
    assert_eq!(
        missing.rtp_parameter_delivery(id),
        Some(RtpParameterDelivery::Awaiting)
    );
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
    let installed = |version, kind, source, config_ordinal| ParameterCommit {
        effect: ParameterEffect::Installed(ParameterKey::new(kind, 0)),
        phase: ParameterPhase::Prefix,
        version,
        source,
        sample_ordinal: None,
        config_ordinal,
    };
    let packets = |units: &[u64]| TapRtpParameter::Packets {
        packet_nal: 0,
        units: units.iter().copied().map(TapUnitId).collect(),
        incomplete: false,
    };
    let source = TapRtpVideoSource {
        record: TapRtpVideoRecord::Configuration,
        binding: 3,
        commits: 0..3,
        selected_after: Some(3),
        changes: vec![
            installed(1, ParameterKind::Sps, packets(&[39]), None),
            installed(2, ParameterKind::Sps, packets(&[40, 42, 41]), Some(0)),
            installed(3, ParameterKind::Pps, TapRtpParameter::Negotiated, Some(1)),
        ],
        parameters: vec![
            (0, packets(&[40, 42, 41])),
            (1, TapRtpParameter::Negotiated),
        ],
        ..negotiated()
    };
    acc.push_tap_event(now, lineage(0, source, &[40, 42, 41]));
    let partial = acc.snapshot().unwrap();
    assert_eq!(
        partial.rtp_parameter_delivery(id),
        Some(RtpParameterDelivery::Observed {
            incomplete: Some(true)
        })
    );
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
    let delivered = acc.snapshot().unwrap();
    let prior = delivered.parameter_declarations(id).unwrap()[0];
    assert!(prior.unit.is_none());
    check_source(&delivered, sps, 0, &[10, 51, 12]);
    assert!(!delivered.parameter_coverage().is_complete());
    // This earlier SPS was replaced before publication. Its source is
    // part of the history only, not a contributor to the emitted bytes.
    acc.push_tap_event(now, packet(39, 9, false));
    let complete = acc.snapshot().unwrap();
    assert_eq!(
        complete.rtp_parameter_delivery(id),
        Some(RtpParameterDelivery::Observed {
            incomplete: Some(false)
        })
    );
    let record = complete.rtp_parameter_record(id).unwrap();
    let changes = complete.parameter_changes(id);
    assert_eq!(changes[0].ordinal, changes[1].ordinal);
    assert_ne!(changes[0].rtp_commit, changes[1].rtp_commit);
    assert_eq!(
        record.change_source(&changes[0]),
        complete.rtp_parameter_source(prior).unwrap()
    );
    assert_eq!(
        record.change_source(&changes[1]),
        complete.rtp_parameter_source(sps).unwrap()
    );
    assert_eq!(
        complete.rtp_parameter_source(prior),
        Some(&RtpParameterSource::Packets {
            packet_nal: 0,
            packets: vec![PacketId(4)],
            incomplete: false,
        })
    );
    assert!(complete.packets[4].frame_id.is_none());
    assert!(!delivered.rtp_parameter_source(prior).unwrap().is_complete());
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
fn a_lost_lineage_event_preserves_decoder_bytes_and_the_last_known_receiver_identity() {
    for missing in [0, 1] {
        for replaced in [false, true] {
            let now = Instant::now();
            let mut acc = LiveSessionAccumulator::new("rtsp", analyzer_inputs::formats::RTSP);
            for frame_seq in 0..3 {
                if frame_seq != missing {
                    let mut source = negotiated();
                    if frame_seq != 0 {
                        source.record = TapRtpVideoRecord::Picture {
                            inserted_prefix: 0,
                            incomplete: false,
                        };
                    }
                    if frame_seq == 2 && replaced {
                        source.table = TapUnitId(90);
                        source.revision = 0;
                    }
                    acc.push_tap_event(now, lineage(frame_seq, source, &[]));
                }
                let (config, picture) = h264_config_and_idr();
                acc.push_media_frame(SequencedMediaFrame {
                    frame_seq,
                    received_at: now,
                    frame: if frame_seq == 0 { config } else { picture },
                });
            }
            let session = acc.snapshot().unwrap();
            let last = FrameId(2);
            assert_eq!(session.avc_decoder_parameters(last).is_some(), !replaced);
            assert_eq!(
                session
                    .presentation()
                    .sample_for_record(last)
                    .unwrap()
                    .configuration
                    .is_some(),
                !replaced
            );
            assert!(!session.frames[2].is_corrupted);
            assert!(!session.parameter_coverage().is_complete());
        }
    }
}

#[test]
fn first_observed_table_does_not_reuse_an_unidentified_installation() {
    let now = Instant::now();
    let mut acc = LiveSessionAccumulator::new("rtsp", analyzer_inputs::formats::RTSP);
    for frame_seq in 0..2 {
        if frame_seq == 1 {
            acc.push_tap_event(now, lineage(frame_seq, negotiated(), &[]));
        }
        acc.push_media_frame(SequencedMediaFrame {
            frame_seq,
            received_at: now,
            frame: h264_config_and_idr().0,
        });
    }
    let session = acc.snapshot().unwrap();
    let owners = session.parameter_declarations(FrameId(1)).unwrap();
    assert_eq!(owners.len(), 2);
    for owner in owners.iter() {
        assert_eq!(
            session.rtp_parameter_source(*owner),
            Some(&RtpParameterSource::Negotiated)
        );
    }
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
    acc.push_tap_event(now, lineage(0, negotiated(), &[]));
    acc.push_media_frame(SequencedMediaFrame {
        frame_seq: 0,
        received_at: now,
        frame: h264_config_and_idr().0,
    });
    // The second publication was lost. Seeing its revision on a picture
    // without a prefix does not mean we received the decoder bytes.
    let unavailable = TapRtpVideoSource {
        revision: 2,
        record: TapRtpVideoRecord::Picture {
            inserted_prefix: 0,
            incomplete: false,
        },
        ..negotiated()
    };
    acc.push_tap_event(now, lineage(1, unavailable, &[]));
    acc.push_media_frame(SequencedMediaFrame {
        frame_seq: 1,
        received_at: now,
        frame: h264_config_and_idr().1,
    });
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
        revision: 2,
        record: TapRtpVideoRecord::Picture {
            inserted_prefix: 2,
            incomplete: false,
        },
        ..negotiated()
    };
    acc.push_tap_event(now, lineage(2, picture, &[]));
    acc.push_media_frame(SequencedMediaFrame {
        frame_seq: 2,
        received_at: now,
        frame,
    });
    let session = acc.snapshot().unwrap();
    let selected = activation(&session, 2);
    assert!(session.avc_decoder_parameters(FrameId(1)).is_none());
    for id in [FrameId(1), FrameId(2)] {
        assert_eq!(
            session
                .presentation()
                .sample_for_record(id)
                .unwrap()
                .configuration,
            None,
            "a skipped publication cannot inherit the previous decoder record"
        );
    }
    let params = session
        .avc_decoder_parameters(FrameId(2))
        .unwrap()
        .decoder_ebsp(0)
        .unwrap();
    assert_eq!(params.0, &SPS[1..]);
    assert_eq!(params.1, &PPS[1..]);
    for owner in [selected.sps.unwrap(), selected.pps.unwrap()] {
        assert_eq!(
            session.rtp_parameter_source(owner),
            Some(&RtpParameterSource::NotCaptured)
        );
    }
    assert_eq!(
        session.parameter_coverage().first_unobserved_record,
        Some(FrameId(1))
    );
    assert!(!session.frames[2].is_corrupted);
}

fn send_pps_tail(socket: &mut std::net::TcpStream, restore: bool) {
    use codec_h264::{nalu::NalUnit, pps::Pps, sps::chroma_format_idc::ChromaFormatIdc};
    use wire_codec::{WireDecode, WireEncode};

    let nals = split_annexb_nalus(Bytes::from_static(include_bytes!(
        "../../../decode/tests/split.h264"
    )));
    let [sps, a, idr, first, last] = nals.as_slice() else {
        panic!("unexpected AVC fixture")
    };
    let mut initial = sps.to_vec();
    initial[3] += 1;
    let mut b = Pps::try_from((
        ChromaFormatIdc::Chroma420,
        &NalUnit::decode_exact(a.clone()).unwrap(),
    ))
    .unwrap();
    b.chroma_qp_index_offset += 1;
    let b = b.try_to_nalu().unwrap().encode_to_bytes().unwrap();
    // The initial SPS change forces a separate publication before
    // the first P picture. Its tail B is pending until the next AU.
    send(socket, 7, 1, 100, true, &stap(&[&initial, a, idr]));
    send(socket, 7, 2, 200, true, sps);
    send(socket, 7, 3, 300, true, &stap(&[first, &b]));
    if restore {
        send(socket, 7, 4, 400, true, a);
        send(socket, 7, 5, 500, true, last);
    } else {
        send(socket, 7, 4, 400, true, last);
    }
}

fn decoder_pps(session: &AnalysisSession, id: FrameId) -> &[u8] {
    session
        .avc_decoder_parameters(id)
        .unwrap()
        .decoder_ebsp(0)
        .unwrap()
        .1
}

#[tokio::test]
async fn rtsp_lost_observations_never_promote_a_tail_or_hide_a_delivered_publication() {
    use analyzer_decode::{DecodeState, VideoDecoder};

    for restore in [false, true] {
        let (tap, frames) = receive_rtp(SessionOptions::ordered(), move |socket| {
            send_pps_tail(socket, restore)
        })
        .await;
        // Replay the very same delivery. A missing observer callback and
        // a configuration filtered out of media delivery are independent.
        let replay = |missing: &[u64], skipped: Option<u64>| {
            let mut acc = LiveSessionAccumulator::new("rtsp", analyzer_inputs::formats::RTSP);
            for (now, event) in tap.snapshot() {
                if let TapEvent::Qos(TapQosEvent::FrameLineage { frame_seq, .. }) = &event
                    && missing.contains(frame_seq)
                {
                    continue;
                }
                acc.push_tap_event(now, event);
            }
            for frame in &frames {
                if Some(frame.frame_seq) != skipped {
                    acc.push_media_frame(frame.clone());
                }
            }
            acc.snapshot().unwrap()
        };
        let complete = replay(&[], None);
        assert!(complete.parameter_coverage().is_complete());
        let last = if restore { 4 } else { 5 };
        assert_eq!(complete.frames.len(), last + 1);
        let id = complete.frames[last].id;
        let original = activation(&complete, last).pps.unwrap();
        let packets = rtp_packets(&complete);
        let (packet_nal, packet) = if restore {
            // The standalone restoration is a decision, not a media link.
            assert!(original.unit.is_none());
            (0, packets[3])
        } else {
            (1, packets[2])
        };
        assert_eq!(
            complete.rtp_parameter_source(original),
            Some(&RtpParameterSource::Packets {
                packet_nal,
                packets: vec![packet],
                incomplete: false,
            })
        );
        let decode = |session: &AnalysisSession| {
            let DecodeState::Ready(frame) = analyzer_decode::playback()
                .video()
                .decode_frame(session, id)
            else {
                panic!("missing last P picture")
            };
            frame.planes
        };
        let expected = decode(&complete);
        let pps = decoder_pps(&complete, id);
        let first = decoder_pps(&complete, FrameId(3));
        assert_eq!(pps == first, restore);
        let all = &[0, 1, 2, 3, 4, 5][..=last];
        for missing in [&[2][..], &[4], &[0, 1, 2], &[2, 3, 4], all] {
            let session = replay(missing, None);
            assert!(!session.parameter_coverage().is_complete());
            assert_eq!(decoder_pps(&session, id), pps);
            assert!(decode(&session).as_u8().unwrap() == expected.as_u8().unwrap());
            let owner = activation(&session, last).pps;
            if !missing.contains(&4) {
                assert_eq!(owner, Some(original));
                assert_eq!(
                    session.rtp_parameter_source(original),
                    complete.rtp_parameter_source(original)
                );
            } else {
                assert!(owner.is_none_or(|owner| session.rtp_parameter_source(owner)
                    == Some(&RtpParameterSource::NotCaptured)));
            }
        }
        if !restore {
            // With neither the new configuration nor its revision in
            // evidence, the last delivered bytes are only a fallback.
            let uncertain = replay(&[2, 3, 4, 5], Some(4));
            assert_eq!(decoder_pps(&uncertain, FrameId(4)), first);
            assert!(activation(&uncertain, 4).pps.is_none());
            assert!(!uncertain.parameter_coverage().is_complete());

            // The observer missed earlier publications, but the final
            // revision now proves that one actual publication is absent.
            for missing in [&[2, 4][..], &[2, 3, 4]] {
                let session = replay(missing, Some(4));
                let picture = FrameId(4);
                assert!(session.avc_decoder_parameters(picture).is_none());
                assert!(
                    session
                        .presentation()
                        .sample_for_record(picture)
                        .unwrap()
                        .configuration
                        .is_none()
                );
            }
        }
    }
}

#[tokio::test]
async fn rtsp_replayed_configuration_keeps_its_original_revision_and_owners() {
    use analyzer_decode::{DecodeState, VideoDecoder};
    let (tap, frames) = receive_rtp(SessionOptions::ordered(), |socket| {
        send_pps_tail(socket, true)
    })
    .await;
    for delayed in [false, true] {
        let mut acc = LiveSessionAccumulator::new("rtsp", analyzer_inputs::formats::RTSP);
        let mut late = None;
        for (now, event) in tap.snapshot() {
            if delayed
                && matches!(
                    &event,
                    TapEvent::Qos(TapQosEvent::FrameLineage { frame_seq: 2, .. })
                )
            {
                late = Some((now, event));
            } else {
                acc.push_tap_event(now, event);
            }
        }
        for frame in &frames {
            acc.push_media_frame(frame.clone());
            if frame.frame_seq == 2 {
                // Live recovery can replay its cached header without producing
                // another publication or another observation in the receiver.
                acc.push_media_frame(frame.clone());
            }
        }
        if let Some((now, event)) = late {
            let before = acc.snapshot().unwrap();
            assert!(before.rtp_parameter_record(FrameId(2)).is_none());
            assert!(before.rtp_parameter_record(FrameId(3)).is_none());
            assert!(before.avc_decoder_parameters(FrameId(4)).is_some());
            assert!(!before.parameter_coverage().is_complete());
            acc.push_tap_event(now, event);
        }
        let session = acc.snapshot().unwrap();
        assert_eq!(session.frames.len(), 6);
        let original = session.rtp_parameter_record(FrameId(2)).unwrap();
        assert_eq!(session.rtp_parameter_record(FrameId(3)), Some(original));
        assert_eq!(
            session.rtp_parameter_delivery(FrameId(3)),
            Some(RtpParameterDelivery::Replay {
                original: FrameId(2)
            })
        );
        let first = FrameId(4);
        let observed = session.rtp_parameter_record(first).unwrap();
        assert!(matches!(
            observed.kind,
            RtpRecordKind::Picture {
                inserted_prefix: 0,
                ..
            }
        ));
        assert!(session.avc_decoder_parameters(first).is_some());
        assert!(
            session
                .presentation()
                .sample_for_record(first)
                .unwrap()
                .configuration
                .is_some()
        );
        assert!(matches!(
            analyzer_decode::playback()
                .video()
                .decode_frame(&session, first),
            DecodeState::Ready(_)
        ));
        // The second unit is the pending PPS, not a slice.
        let selected = session
            .parameter_activation(session.frames[4].sub_units[0])
            .unwrap();
        assert_eq!(selected.sps.unwrap().frame, FrameId(2));
        assert_eq!(selected.pps.unwrap().frame, FrameId(0));
        assert!(session.parameter_changes(FrameId(3)).is_empty());
        assert!(session.parameter_coverage().is_complete());
    }
}

#[tokio::test]
async fn rtsp_replay_cannot_account_for_a_different_missing_publication() {
    let (tap, frames) = receive_rtp(SessionOptions::ordered(), |socket| {
        send_pps_tail(socket, false)
    })
    .await;
    let mut acc = LiveSessionAccumulator::new("rtsp", analyzer_inputs::formats::RTSP);
    for (now, event) in tap.snapshot() {
        if !matches!(
            &event,
            TapEvent::Qos(TapQosEvent::FrameLineage {
                frame_seq: 2..=4,
                ..
            })
        ) {
            acc.push_tap_event(now, event);
        }
    }
    for frame in frames {
        match frame.frame_seq {
            2 => {
                // One publication delivered twice.
                acc.push_media_frame(frame.clone());
                acc.push_media_frame(frame);
            }
            4 => {} // A second publication never delivered.
            _ => acc.push_media_frame(frame),
        }
    }
    let session = acc.snapshot().unwrap();
    let last = FrameId(5);
    assert_eq!(session.rtp_parameter_record(last).unwrap().revision, 3);
    assert!(session.avc_decoder_parameters(last).is_none());
    assert!(
        session
            .presentation()
            .sample_for_record(last)
            .unwrap()
            .configuration
            .is_none()
    );
}
