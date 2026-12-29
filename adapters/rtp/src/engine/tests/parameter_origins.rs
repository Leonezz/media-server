use std::num::NonZeroU32;

use codec_hevc::params::{HevcPps, HevcSps, HevcVps};
use rtp_formats::packet::sequencer::ParameterOrigin;

use super::*;

fn receiver(hevc: bool) -> RtpIngestTrackEngine {
    let mut map = avc_map();
    let fmtp = if hevc {
        map.encoding_name = "H265".into();
        None
    } else {
        Some(FormatParameters {
            fmt: 96,
            params: "packetization-mode=1".into(),
        })
    };
    RtpIngestTrackEngine::from_sdp(
        SDPMediaType::Video,
        &map,
        fmtp.as_ref(),
        64,
        Duration::from_millis(40),
    )
    .unwrap()
}

fn input(seq: u16, unit: u64, timestamp: u32, marker: bool, payload: &[u8]) -> RtpTrivialPacket {
    let mut packet = rtp_packet(7, seq, timestamp, 96, &[]);
    packet.header.origins = PacketOrigins::single(unit);
    packet.header.marker = marker;
    packet.payload = Bytes::copy_from_slice(payload);
    packet
}

fn aggregate(header: &[u8], nals: &[&[u8]]) -> Vec<u8> {
    let mut bytes = header.to_vec();
    for nal in nals {
        bytes.extend_from_slice(&u16::try_from(nal.len()).unwrap().to_be_bytes());
        bytes.extend_from_slice(nal);
    }
    bytes
}

fn feed(
    receiver: &mut RtpIngestTrackEngine,
    packets: Vec<RtpTrivialPacket>,
) -> Vec<RtpIngestFrame> {
    let mut frames = Vec::new();
    let now = Instant::now();
    for packet in packets {
        let out = receiver.push_rtp(now, packet).unwrap();
        assert!(
            out.rejected_packets.is_empty(),
            "{:?}",
            out.rejected_packets
        );
        assert!(out.rejected_units.is_empty(), "{:?}", out.rejected_units);
        assert!(out.discontinuity.is_none());
        frames.extend(out.frames);
    }
    frames
}

fn config(frame: &RtpIngestFrame) -> &ParameterOrigins {
    assert!(frame.frame.is_sequence_header());
    assert!(frame.origins.known_units().is_empty());
    let RtpParameterRecord::Configuration(origins) = &frame.parameters.as_ref().unwrap().record
    else {
        panic!("expected a published in-band configuration")
    };
    assert!(!origins.omitted());
    origins
}

fn check_packet(origins: &ParameterOrigins, index: usize, nal: usize, units: &[u64]) {
    let (ordinal, origin) = &origins.entries()[index];
    assert_eq!(*ordinal, index);
    let ParameterOrigin::Packets {
        packet_nal,
        packets,
        ..
    } = origin
    else {
        panic!("expected traced input at {index}: {origin:?}")
    };
    assert_eq!(*packet_nal, nal);
    assert_eq!(packets.units(), units);
}

fn check_delivery(expected: &[RtpIngestFrame], actual: &[RtpIngestFrame]) {
    fn bytes(frame: &MediaFrame) -> Vec<Bytes> {
        match frame {
            MediaFrame::Video {
                payload: VideoFrameUnit::H264 { nal_units },
                ..
            } => nal_units
                .iter()
                .map(|nal| nal.encode_to_bytes().unwrap())
                .collect(),
            MediaFrame::Video {
                payload: VideoFrameUnit::Hevc { nal_units },
                ..
            } => nal_units
                .iter()
                .map(|nal| nal.encode_to_bytes().unwrap())
                .collect(),
            _ => panic!("expected picture"),
        }
    }
    assert_eq!(expected.len(), 2);
    assert_eq!(actual.len(), 2);
    let (
        MediaFrame::VideoConfig { config: first, .. },
        MediaFrame::VideoConfig { config: next, .. },
    ) = (&expected[0].frame, &actual[0].frame)
    else {
        panic!("expected configuration")
    };
    assert!(first.same_decoder_config(next));
    assert_eq!(bytes(&expected[1].frame), bytes(&actual[1].frame));
    for (a, b) in expected.iter().zip(actual) {
        assert_eq!(a.rtp_timestamp, b.rtp_timestamp);
        assert_eq!(
            a.frame.get_presentation_timestamp_ns(),
            b.frame.get_presentation_timestamp_ns()
        );
        assert_eq!(a.frame.is_video_key_frame(), b.frame.is_video_key_frame());
    }
}

#[test]
fn packetization_changes_provenance_but_preserves_decoder_state_and_media() {
    let size = NonZeroU32::new(128).unwrap();
    let vps = HevcVps::default().to_nalu().encode_to_bytes().unwrap();
    let hevc_sps = HevcSps::minimal_main(size, size, Default::default())
        .to_nalu()
        .encode_to_bytes()
        .unwrap();
    let hevc_pps = HevcPps::default().to_nalu().encode_to_bytes().unwrap();
    for hevc in [false, true] {
        let [sps, pps, idr, ap, fu]: [&[u8]; 5] = if hevc {
            [
                &hevc_sps,
                &hevc_pps,
                &[0x26, 1, 0xaa],
                &[0x60, 1],
                &[0x62, 1],
            ]
        } else {
            [SPS, PPS, IDR, &[0x78], &[0x7c]]
        };
        let start = usize::from(hevc);
        let mut standalone = vec![
            input(10, 41, 100, true, sps),
            input(11, 42, 200, true, pps),
            input(12, 43, 300, true, idr),
        ];
        if hevc {
            standalone.insert(0, input(9, 40, 90, true, &vps));
        }
        let single = feed(&mut receiver(hevc), standalone.clone());
        let origins = config(&single[0]);
        assert_eq!(origins.entries().len(), 2 + start);
        if hevc {
            check_packet(origins, 0, 0, &[40]);
        }
        check_packet(origins, start, 0, &[41]);
        check_packet(origins, start + 1, 0, &[42]);
        assert_eq!(single[1].origins.units(), &[43]);
        let RtpParameterRecord::Picture {
            inserted_prefix,
            nals,
        } = &single[1].parameters.as_ref().unwrap().record
        else {
            panic!("expected picture")
        };
        assert_eq!(*inserted_prefix, 2 + start);
        assert!(nals.entries().is_empty());

        for packet in &mut standalone {
            packet.header.origins = PacketOrigins::default();
        }
        let unobserved = feed(&mut receiver(hevc), standalone);
        assert!(unobserved.iter().all(|f| f.parameters.is_none()));
        check_delivery(&single, &unobserved);

        // Prefix order differs from both the packet order and decoder order.
        let mut grouped = vec![pps, sps, idr];
        if hevc {
            grouped.insert(1, &vps);
        }
        let grouped = feed(
            &mut receiver(hevc),
            vec![input(10, 95, 300, true, &aggregate(ap, &grouped))],
        );
        check_delivery(&single, &grouped);
        let origins = config(&grouped[0]);
        if hevc {
            check_packet(origins, 0, 1, &[95]);
        }
        check_packet(origins, start, 1 + start, &[95]);
        check_packet(origins, start + 1, 0, &[95]);
        assert_eq!(grouped[1].origins.units(), &[95]);

        let ty = if hevc { 33 } else { 7 };
        let body = &sps[1 + start..];
        let mut packets = vec![
            input(10, 80, 100, false, &[fu, &[0x80 | ty], &body[..2]].concat()),
            input(12, 81, 100, true, &[fu, &[0x40 | ty], &body[5..]].concat()),
            input(11, 89, 100, false, &[fu, &[ty], &body[2..5]].concat()),
            input(13, 91, 200, true, pps),
            input(14, 92, 300, true, idr),
        ];
        if hevc {
            packets.insert(0, input(9, 78, 90, true, &vps));
        }
        let fragmented = feed(&mut receiver(hevc), packets.clone());
        check_delivery(&single, &fragmented);
        check_packet(config(&fragmented[0]), start, 0, &[80, 89, 81]);
        check_packet(config(&fragmented[0]), start + 1, 0, &[91]);
        assert_eq!(fragmented[1].origins.units(), &[92]);
        packets[2 + start].header.origins = PacketOrigins::unmapped();
        let partial = feed(&mut receiver(hevc), packets);
        check_delivery(&single, &partial);
        let ParameterOrigin::Packets { packets, .. } = &config(&partial[0]).entries()[start].1
        else {
            panic!("expected partial fragment evidence")
        };
        assert!(packets.units().is_empty());
        assert_eq!(packets.known_units(), &[80, 81]);
    }
}

#[test]
fn avc_pending_tail_and_failed_trial_cannot_reassign_the_active_prefix() {
    let mut avc = receiver(false);
    let mut changed = SPS.to_vec();
    changed[3] += 1;
    let prefix = feed(
        &mut avc,
        vec![
            input(1, 100, 10, true, SPS),
            input(2, 101, 20, true, PPS),
            input(3, 102, 30, true, &aggregate(&[0x78], &[SPS, IDR, &changed])),
        ],
    );
    check_packet(config(&prefix[0]), 0, 0, &[100]);
    check_packet(config(&prefix[0]), 1, 0, &[101]);
    let failed = avc
        .push_rtp(
            Instant::now(),
            input(4, 103, 40, true, &aggregate(&[0x78], &[SPS, &[0x68], IDR])),
        )
        .unwrap();
    assert_eq!(failed.rejected_packets.len(), 1);
    assert!(failed.frames.is_empty());
    let next = feed(&mut avc, vec![input(5, 104, 50, true, IDR)]);
    check_packet(config(&next[0]), 0, 2, &[102]);
    check_packet(config(&next[0]), 1, 0, &[101]);
    assert_eq!(next[1].origins.units(), &[104]);
    assert_eq!(next[0].parameters.as_ref().unwrap().scope.table, 100);
    let mut replacement = input(1, 150, 10, true, &aggregate(&[0x78], &[SPS, PPS, IDR]));
    replacement.header.ssrc = 8;
    let replaced = feed(&mut avc, vec![replacement]);
    assert_eq!(replaced[0].parameters.as_ref().unwrap().scope.table, 150);
    check_packet(config(&replaced[0]), 0, 0, &[150]);
    check_packet(config(&replaced[0]), 1, 1, &[150]);
}

#[test]
fn first_input_can_be_repaired_without_claiming_its_trigger_as_a_contributor() {
    let mut repaired = input(1, 0, 100, true, SPS);
    repaired.header.origins = PacketOrigins::recovered_by(53);
    let frames = feed(
        &mut receiver(false),
        vec![
            repaired,
            input(2, 53, 200, true, PPS),
            input(3, 54, 300, true, IDR),
        ],
    );
    let trace = frames[0].parameters.as_ref().unwrap();
    assert_eq!(
        (trace.scope.table, trace.scope.epoch, trace.scope.revision),
        (53, 0, 1)
    );
    assert_eq!(frames[1].parameters.as_ref().unwrap().scope.revision, 1);
    let origins = config(&frames[0]);
    let ParameterOrigin::Packets { packets, .. } = &origins.entries()[0].1 else {
        panic!("expected an observed repair")
    };
    assert!(packets.observed() && packets.known_units().is_empty());
    check_packet(origins, 1, 0, &[53]);
}
