use std::num::NonZeroU32;

use codec_common::video::{ParameterEffect, ParameterKey, ParameterKind, ParameterPhase};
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
    let first = prefix[1].parameters.as_ref().unwrap();
    assert_eq!(first.binding, 2);
    let [tail] = first.changes.entries() else {
        panic!("expected a single tail change")
    };
    assert_eq!(
        (tail.version, tail.phase, tail.sample_ordinal),
        (3, ParameterPhase::Tail, None)
    );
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
    assert_eq!(
        next[0]
            .parameters
            .as_ref()
            .unwrap()
            .changes
            .selected_after(),
        Some(0)
    );
    assert_eq!(
        next[1]
            .parameters
            .as_ref()
            .unwrap()
            .changes
            .selected_after(),
        None
    );
    assert_eq!(next[1].origins.units(), &[104]);
    assert_eq!(next[0].parameters.as_ref().unwrap().scope.table, 100);
    for frame in &next {
        let trace = frame.parameters.as_ref().unwrap();
        assert_eq!(trace.binding, 3);
        assert!(
            trace.changes.entries().is_empty(),
            "no failed trial or repeated tail"
        );
    }
    let mut replacement = input(1, 150, 10, true, &aggregate(&[0x78], &[SPS, PPS, IDR]));
    replacement.header.ssrc = 8;
    let replaced = feed(&mut avc, vec![replacement]);
    assert_eq!(replaced[0].parameters.as_ref().unwrap().scope.table, 150);
    assert_eq!(replaced[0].parameters.as_ref().unwrap().binding, 2);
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

#[test]
fn avc_publication_deduplication_does_not_erase_installs_or_promote_repeats() {
    let mut changed = SPS.to_vec();
    changed[3] += 1;
    let key = ParameterKey::new(ParameterKind::Sps, 0);
    for replace in [false, true] {
        for separate in [false, true] {
            let mut rx = receiver(false);
            let initial = feed(
                &mut rx,
                vec![input(
                    1,
                    100,
                    10,
                    true,
                    &aggregate(&[0x78], &[SPS, PPS, IDR]),
                )],
            );
            let config = initial[0].parameters.as_ref().unwrap();
            assert_eq!(config.binding, 2);
            assert_eq!(config.commits, 0..2);
            assert_eq!(config.changes.selected_after(), Some(2));
            assert_eq!(initial[1].parameters.as_ref().unwrap().commits, 2..2);
            assert_eq!(config.changes.entries().len(), 2);
            let first = if replace { changed.as_slice() } else { SPS };
            let group = if separate {
                vec![
                    input(2, 101, 20, true, first),
                    input(3, 102, 30, true, SPS),
                    input(4, 103, 40, true, IDR),
                ]
            } else {
                vec![input(
                    2,
                    101,
                    20,
                    true,
                    &aggregate(&[0x78], &[first, SPS, IDR]),
                )]
            };
            let next = feed(&mut rx, group);
            assert_eq!(next.len(), 1, "the previous avcC still applies");
            let image = next[0].parameters.as_ref().unwrap();
            assert_eq!(image.scope.revision, config.scope.revision);
            assert_eq!(image.binding, if replace { 4 } else { 2 });
            assert_eq!(image.commits, 2..4);
            assert_eq!(image.changes.selected_after(), replace.then_some(2));
            assert_eq!(image.changes.entries().len(), 2);
            for (index, change) in image.changes.entries().iter().enumerate() {
                assert_eq!(change.phase, ParameterPhase::Prefix);
                assert_eq!(change.sample_ordinal, None);
                assert_eq!(change.config_ordinal, (replace && index == 1).then_some(0));
                let ParameterOrigin::Packets {
                    packet_nal,
                    packets,
                    ..
                } = &change.source
                else {
                    panic!("missing installation source")
                };
                assert_eq!(*packet_nal, if separate { 0 } else { index });
                assert_eq!(
                    packets.units(),
                    &[if separate { 101 + index as u64 } else { 101 }]
                );
                if replace {
                    assert_eq!(change.effect, ParameterEffect::Installed(key));
                    assert_eq!(change.version, 3 + index as u64);
                } else {
                    assert_eq!(change.effect, ParameterEffect::Unchanged(key));
                    assert_eq!(change.version, 2);
                }
            }
            let later = feed(
                &mut rx,
                vec![input(if separate { 5 } else { 3 }, 104, 50, true, IDR)],
            );
            let repeated = later[0].parameters.as_ref().unwrap();
            assert_eq!(repeated.binding, image.binding);
            assert_eq!(repeated.commits, 4..4);
            assert!(repeated.changes.entries().is_empty());
            assert_eq!(repeated.changes.selected_after(), None);
        }
    }
}

#[test]
fn avc_tail_commit_never_changes_the_binding_of_its_picture() {
    let mut rx = receiver(false);
    let mut changed = avc_pps();
    changed.pic_init_qp_minus26 += 1;
    let replacement = changed.try_to_nalu().unwrap().encode_to_bytes().unwrap();
    let packets = vec![
        input(1, 100, 10, true, &aggregate(&[0x78], &[SPS, PPS, IDR])),
        input(
            2,
            101,
            20,
            true,
            &aggregate(
                &[0x78],
                &[&[0x41, 0x9a, 0x26, 0xc8, 0x4b, 0xff], &replacement],
            ),
        ),
        input(3, 102, 30, true, PPS),
        input(4, 103, 40, true, IDR),
    ];
    let frames = feed(&mut rx, packets.clone());
    assert_eq!(frames.len(), 4);
    let p = frames[2].parameters.as_ref().unwrap();
    assert_eq!(p.binding, 2);
    let [tail] = p.changes.entries() else {
        panic!("expected one delayed installation")
    };
    assert_eq!(
        (
            tail.phase,
            tail.version,
            tail.sample_ordinal,
            tail.config_ordinal
        ),
        (ParameterPhase::Tail, 3, Some(1), None)
    );
    let next = frames[3].parameters.as_ref().unwrap();
    assert_eq!((next.scope.revision, next.binding), (1, 4));
    let [restored] = next.changes.entries() else {
        panic!("expected one restoration")
    };
    assert_eq!(
        (
            restored.phase,
            restored.version,
            restored.sample_ordinal,
            restored.config_ordinal
        ),
        (ParameterPhase::Prefix, 4, None, Some(1))
    );
    assert!(
        matches!(&restored.source, ParameterOrigin::Packets { packets, .. } if packets.units()==[102])
    );

    let unobserved = feed(
        &mut receiver(false),
        packets
            .into_iter()
            .map(|mut packet| {
                packet.header.origins = PacketOrigins::default();
                packet
            })
            .collect(),
    );
    assert!(unobserved.iter().all(|frame| frame.parameters.is_none()));
    assert_eq!(frames.len(), unobserved.len());
    for (a, b) in frames.iter().zip(unobserved).skip(1) {
        let (
            MediaFrame::Video {
                payload: VideoFrameUnit::H264 { nal_units: a },
                ..
            },
            MediaFrame::Video {
                payload: VideoFrameUnit::H264 { nal_units: b },
                ..
            },
        ) = (&a.frame, &b.frame)
        else {
            panic!("expected AVC samples")
        };
        assert_eq!(a, b);
    }
}

#[test]
fn hevc_cached_vps_and_partial_fu_keep_their_own_installations() {
    let size = NonZeroU32::new(128).unwrap();
    let vps = HevcVps::default().to_nalu().encode_to_bytes().unwrap();
    let sps = HevcSps::minimal_main(size, size, Default::default())
        .to_nalu()
        .encode_to_bytes()
        .unwrap();
    let pps = HevcPps::default().to_nalu().encode_to_bytes().unwrap();
    let idr = &[0x26, 1, 0xaa];
    let mut first = input(
        3,
        102,
        30,
        false,
        &[&[0x62, 1, 0xa1][..], &sps[2..6]].concat(),
    );
    first.header.origins = PacketOrigins::default();
    let last = input(
        4,
        103,
        30,
        true,
        &[&[0x62, 1, 0x61][..], &sps[6..]].concat(),
    );
    // The very first observable input may be the end of this FU.
    let late = feed(
        &mut receiver(true),
        vec![
            first.clone(),
            last.clone(),
            input(5, 104, 40, true, &aggregate(&[0x60, 1], &[&vps, &pps, idr])),
        ],
    );
    let ParameterOrigin::Packets { packets, .. } = &config(&late[0]).entries()[1].1 else {
        panic!("the known end was lost when observation began inside a FU")
    };
    assert_eq!(packets.known_units(), &[103]);
    assert!(packets.units().is_empty());
    let frames = feed(
        &mut receiver(true),
        vec![
            input(1, 100, 10, true, &vps),
            input(2, 101, 20, true, idr),
            first,
            last,
            input(5, 104, 40, true, &pps),
            input(6, 105, 50, true, idr),
            input(7, 106, 60, true, &aggregate(&[0x60, 1], &[&sps, idr])),
        ],
    );
    assert_eq!(frames.len(), 4);
    let partial = frames[0].parameters.as_ref().unwrap();
    let [vps] = partial.changes.entries() else {
        panic!("missing partial prefix")
    };
    assert_eq!(
        (partial.binding, vps.config_ordinal, vps.sample_ordinal),
        (0, None, Some(0))
    );
    assert_eq!((partial.commits.clone(), vps.version), (0..1, 1));
    assert_eq!(partial.changes.selected_after(), None);
    let full = frames[1].parameters.as_ref().unwrap();
    assert_eq!(full.commits, 1..3);
    assert_eq!(full.changes.selected_after(), Some(2));
    let [sps, pps] = full.changes.entries() else {
        panic!("cached VPS was installed again")
    };
    assert_eq!(
        (full.binding, sps.config_ordinal, pps.config_ordinal),
        (3, Some(1), Some(2))
    );
    let ParameterOrigin::Packets { packets, .. } = &sps.source else {
        panic!("missing FU origin")
    };
    assert_eq!(packets.known_units(), &[103]);
    assert!(packets.units().is_empty());
    check_packet(config(&frames[1]), 0, 0, &[100]);
    let repeat = frames[3].parameters.as_ref().unwrap();
    assert_eq!(repeat.binding, full.binding);
    let [same] = repeat.changes.entries() else {
        panic!("expected an actual repeat")
    };
    assert_eq!(
        same.effect,
        ParameterEffect::Unchanged(ParameterKey::new(ParameterKind::Sps, 0))
    );
}

#[test]
fn hevc_pending_replacement_commits_only_after_dependency_resolution() {
    let size = NonZeroU32::new(128).unwrap();
    let vps = HevcVps::default().to_nalu().encode_to_bytes().unwrap();
    let mut sps = HevcSps::minimal_main(size, size, Default::default());
    let mut pps = HevcPps::default();
    let sps0 = sps.to_nalu().encode_to_bytes().unwrap();
    let pps0 = pps.to_nalu().encode_to_bytes().unwrap();
    sps.sps_id = codec_hevc::params::HevcSpsId::try_new(1).unwrap();
    pps.sps_id = sps.sps_id;
    let sps1 = sps.to_nalu().encode_to_bytes().unwrap();
    let pps1 = pps.to_nalu().encode_to_bytes().unwrap();
    let idr = &[0x26, 1, 0xaa];
    let frames = feed(
        &mut receiver(true),
        vec![
            input(
                1,
                100,
                10,
                true,
                &aggregate(&[0x60, 1], &[&vps, &sps0, &pps0, idr]),
            ),
            input(2, 101, 20, true, &sps1),
            input(3, 102, 30, true, idr),
            input(4, 103, 40, true, &pps1),
            input(5, 104, 50, true, idr),
        ],
    );
    assert_eq!(frames.len(), 5);
    let waiting = frames[2].parameters.as_ref().unwrap();
    assert_eq!((waiting.binding, waiting.commits.clone()), (3, 3..3));
    assert_eq!(waiting.changes.selected_after(), None);
    let resolved = frames[3].parameters.as_ref().unwrap();
    assert_eq!((resolved.binding, resolved.commits.clone()), (5, 3..6));
    assert_eq!(resolved.changes.selected_after(), Some(3));
    let [removed, sps, pps] = resolved.changes.entries() else {
        panic!("expected replacement of SPS0 and new SPS1/PPS0, with the cached VPS unchanged")
    };
    assert_eq!(
        removed.effect,
        ParameterEffect::Invalidated(ParameterKey::new(ParameterKind::Sps, 0))
    );
    assert_eq!(removed.source, sps.source);
    assert_eq!((sps.version, sps.config_ordinal), (4, Some(1)));
    assert_eq!((pps.version, pps.config_ordinal), (5, Some(2)));
    let origins = config(&frames[3]);
    check_packet(origins, 0, 0, &[100]);
    check_packet(origins, 1, 0, &[101]);
    check_packet(origins, 2, 0, &[103]);
    assert_eq!(
        frames[4].parameters.as_ref().unwrap().binding,
        resolved.binding
    );
}

#[test]
fn recovery_can_publish_a_configuration_while_filtering_its_picture_and_defer_only_the_tail() {
    let mut rx = receiver(false);
    let mut changed = SPS.to_vec();
    changed[3] += 1;
    let p = &[0x41, 0x9a, 0x26, 0xc8, 0x4b, 0xff];
    rx.feed_ordered_packets(vec![input(
        1,
        100,
        10,
        true,
        &aggregate(&[0x78], &[SPS, PPS, IDR]),
    )]);
    let out = rx.feed_ordered_packets(vec![
        input(3, 102, 30, true, IDR), // first suffix following the missing packet
        input(4, 103, 40, true, &aggregate(&[0x78], &[&changed, p, SPS])),
        input(5, 104, 50, true, IDR),
    ]);
    assert!(out.discontinuity.is_some());
    let [published, recovered, image] = out.frames.as_slice() else {
        panic!("expected two configurations and the independently decodable picture")
    };
    for (frame, version, ordinal) in [(published, 3, 0), (recovered, 4, 2)] {
        let trace = frame.parameters.as_ref().unwrap();
        assert_eq!(trace.binding, version);
        let [change] = trace.changes.entries() else {
            panic!("each update is committed once")
        };
        assert_eq!(
            (
                change.phase,
                change.version,
                change.config_ordinal,
                change.sample_ordinal
            ),
            (ParameterPhase::Prefix, version, Some(0), None)
        );
        check_packet(config(frame), 0, ordinal, &[103]);
    }
    let trace = image.parameters.as_ref().unwrap();
    assert_eq!(trace.binding, 4);
    assert!(trace.changes.entries().is_empty());
    assert_eq!(image.origins.units(), &[104]);
}

#[test]
fn avc_first_sps_is_installed_before_the_first_usable_record() {
    let frames = feed(
        &mut receiver(false),
        vec![
            input(1, 90, 10, true, &aggregate(&[0x78], &[SPS, IDR])),
            input(2, 91, 20, true, &aggregate(&[0x78], &[PPS, IDR])),
        ],
    );
    let [before, configuration, picture] = frames.as_slice() else {
        panic!("expected a picture before the first avcC")
    };
    let partial = before.parameters.as_ref().unwrap();
    assert_eq!((partial.binding, partial.commits.clone()), (0, 0..1));
    assert_eq!(partial.changes.selected_after(), None);
    let sps = &partial.changes.entries()[0];
    assert_eq!(
        (sps.version, sps.sample_ordinal, sps.config_ordinal),
        (1, Some(0), None)
    );
    let full = configuration.parameters.as_ref().unwrap();
    assert_eq!((full.binding, full.commits.clone()), (2, 1..2));
    assert_eq!(full.changes.selected_after(), Some(1));
    check_packet(config(configuration), 0, 0, &[90]);
    check_packet(config(configuration), 1, 0, &[91]);
    assert_eq!(picture.parameters.as_ref().unwrap().binding, 2);
}

#[test]
fn avc_an_incomplete_table_advances_the_commit_cursor_without_publishing_a_new_binding() {
    let sample = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../analyzer/decode/tests/avc_cavlc.h264"
    ));
    let other = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../codec/h264/tests/fixtures/422-cavlc.264"
    ));
    let mut nals = wire_codec::nalu::find_annexb_nalu_ranges(sample).map(|(_, span)| &sample[span]);
    let (sps, pps, idr) = (
        nals.next().unwrap(),
        nals.next().unwrap(),
        nals.next().unwrap(),
    );
    let sps_422 = &other[wire_codec::nalu::find_annexb_nalu_ranges(other)
        .next()
        .unwrap()
        .1];
    let mut rx = receiver(false);
    let first = feed(
        &mut rx,
        vec![input(1, 9, 10, true, &aggregate(&[0x78], &[sps, pps, idr]))],
    );
    let before = first[0].parameters.as_ref().unwrap();
    let waiting = feed(
        &mut rx,
        vec![input(2, 10, 20, true, &aggregate(&[0x78], &[sps_422, idr]))],
    );
    assert_eq!(waiting.len(), 1);
    let updating = waiting[0].parameters.as_ref().unwrap();
    assert_eq!(updating.binding, before.binding);
    assert_eq!(updating.scope.revision, before.scope.revision);
    assert_eq!(updating.commits, 2..4);
    assert_eq!(updating.changes.selected_after(), None);
    assert_eq!(updating.changes.entries().last().unwrap().version, 3);
    assert!(
        updating
            .changes
            .entries()
            .iter()
            .all(|change| change.config_ordinal.is_none())
    );
    let restored = feed(
        &mut rx,
        vec![input(
            3,
            11,
            30,
            true,
            &aggregate(&[0x78], &[sps, pps, idr]),
        )],
    );
    let after = restored[0].parameters.as_ref().unwrap();
    assert_eq!(after.commits.start, updating.commits.end);
    assert!(after.binding > 3);
    assert_eq!(after.scope.revision, before.scope.revision);

    // B forms an active record only when its own group closes before C.
    // In both cases the picture follows all three candidate changes.
    let mut b = sps.to_vec();
    b[3] += 1;
    for separate in [false, true] {
        let mut packets = vec![input(1, 9, 10, true, &aggregate(&[0x78], &[sps, pps, idr]))];
        if separate {
            packets.push(input(2, 10, 20, true, &b));
            packets.push(input(3, 11, 30, true, &aggregate(&[0x78], &[sps_422, idr])));
        } else {
            packets.push(input(
                2,
                10,
                20,
                true,
                &aggregate(&[0x78], &[&b, sps_422, idr]),
            ));
        }
        let output = feed(&mut receiver(false), packets);
        assert_eq!(output.len(), if separate { 4 } else { 3 });
        let batch = output[2].parameters.as_ref().unwrap();
        let [valid, _, incomplete] = batch.changes.entries() else {
            panic!("expected two installations and one dependency change")
        };
        assert_eq!(batch.commits, 2..5);
        assert_eq!(batch.changes.selected_after(), separate.then_some(1));
        assert_eq!(
            (valid.version, valid.config_ordinal),
            (3, separate.then_some(0))
        );
        assert_eq!((incomplete.version, incomplete.config_ordinal), (4, None));
        let last = output.last().unwrap();
        let binding = if separate { 3 } else { 2 };
        assert_eq!(batch.binding, binding);
        assert_eq!(last.parameters.as_ref().unwrap().binding, binding);
        let MediaFrame::Video {
            payload: VideoFrameUnit::H264 { nal_units },
            ..
        } = &last.frame
        else {
            panic!("expected an IDR")
        };
        assert_eq!(
            nal_units[0].encode_to_vec().unwrap(),
            if separate { &b[..] } else { sps }
        );
    }
}
