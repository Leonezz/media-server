//! Cross the same negotiated track and transport window used by RTSP in both directions.
use std::time::{Duration, Instant};

use bytes::Bytes;
use codec_common::{
    FrameType, MediaFrameTimestamp,
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};
use codec_vvc::{
    VvcAccessUnit, VvcAccessUnitAssembler, VvcAnnexB, VvcNalUnit, VvcNaluHeader, VvcNaluType,
};
use media_core::MediaFrame;
use rtp_adapter::{
    RtpEgressTrackEngine, RtpIngestTrackEngine,
    errors::RtpAdapterError,
    sdp::{RtpMediaParameters, RtpTrackSpec},
};
use rtp_formats::{
    codec::vvc::{RtpVvcFmtp, VvcDonMode, VvcPacketizer, VvcRtpPacket, VvcRtpPayload},
    errors::{ReassemblyError, RtpError},
    header::RtpHeaderBuilder,
    packet::{RtpTrivialPacket, sequencer::PacketOrigins},
    payload_types::RtpVideoCodec,
};
use sdp_formats::session::{SDPMediaType, Sdp};
use wire_codec::{WireDecode, WireDecodeWith, WireEncode};
use yams_diagnostics::find_source;

const VTM: &[u8] = include_bytes!("../../../analyzer/inputs/tests/vtm.vvc");
const MTU: usize = 48;
const GAP: Duration = Duration::from_millis(20);

fn pictures() -> Vec<VvcAccessUnit> {
    let stream = VvcAnnexB::decode_exact(Bytes::from_static(VTM)).unwrap();
    let mut assembler = VvcAccessUnitAssembler::default();
    let mut pictures = Vec::new();
    for record in stream.units() {
        pictures.extend(assembler.push(record.nal.clone(), ()).unwrap());
    }
    pictures.extend(assembler.finish().unwrap());
    assert_eq!(pictures.len(), 3);
    pictures
}

fn receiver(spec: &RtpTrackSpec) -> RtpIngestTrackEngine {
    RtpIngestTrackEngine::from_sdp(SDPMediaType::Video, &spec.map, spec.fmtp.as_ref(), 64, GAP)
        .unwrap()
}

fn picture(au: &VvcAccessUnit, pts: u64) -> MediaFrame {
    MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VVC,
            if au.is_random_access() {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            },
            MediaFrameTimestamp::new(pts, 0),
        ),
        payload: VideoFrameUnit::Vvc {
            unit: Box::new(au.clone()),
        },
    }
}

fn packetize(tx: &mut RtpEgressTrackEngine, au: &VvcAccessUnit, pts: u64) -> Vec<RtpTrivialPacket> {
    tx.cache_config(MediaFrame::VideoConfig {
        config: Box::new(au.config().clone().into()),
        timestamp_nano: pts,
        layer_id: None,
    })
    .unwrap();
    assert!(!tx.has_pending());
    tx.begin_frame(picture(au, pts)).unwrap();
    let mut packets = Vec::new();
    assert!(matches!(
        tx.take_batch(1, 1),
        Err(RtpAdapterError::BatchTooSmall(_))
    ));
    while tx.has_pending() {
        let batch = tx.take_batch(2, 2 * MTU).unwrap();
        assert_eq!(batch.clock.is_some(), packets.is_empty());
        if let Some(clock) = batch.clock {
            assert_eq!(clock.pts_ns, pts);
            assert_eq!(clock.rtp_timestamp, batch.packets[0].header.timestamp);
        }
        packets.extend(batch.packets);
    }
    packets
}

fn payload(packet: &RtpTrivialPacket) -> VvcRtpPayload {
    VvcRtpPacket::decode_with_exact(packet.payload.clone(), VvcDonMode::InOrder)
        .unwrap()
        .payload
}

#[test]
fn h266_track_requires_dynamic_pt_and_uses_only_its_own_in_order_fmtp() {
    for (pt, clock) in [(35, 90_000), (95, 90_000), (128, 90_000), (96, 48_000)] {
        assert!(RtpTrackSpec::negotiated(RtpVideoCodec::H266, pt, clock, None, None).is_err());
    }
    let unsupported = "sprop-max-don-diff=1;sprop-depack-buf-bytes=512";
    let err = RtpTrackSpec::negotiated(RtpVideoCodec::H266, 96, 90_000, None, Some(unsupported))
        .unwrap_err();
    assert!(matches!(
        find_source::<RtpError>(&err),
        Some(RtpError::VvcInterleavingUnsupported)
    ));
    let sdp = Sdp::reader()
        .read_from(&format!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n\
         m=video 9 RTP/AVP 96 117 118\r\n\
         a=rtpmap:96 H266/90000\r\na=rtpmap:117 H266/90000\r\na=rtpmap:118 rtx/90000\r\n\
         a=fmtp:118 apt=117\r\na=fmtp:117 sprop-max-don-diff=0\r\na=fmtp:96 {unsupported}\r\n"
        ))
        .unwrap();
    let mut spec = RtpTrackSpec::select(&sdp.media_description[0])
        .unwrap()
        .unwrap();
    assert_eq!(spec.map.payload_type, 117);
    assert_eq!(spec.fmtp.as_ref().unwrap().fmt, 117);
    assert_eq!(spec.packetizer(7, MTU).unwrap().payload_type(), 117);
    assert_eq!(receiver(&spec).clock_rate(), 90_000);
    spec.fmtp.as_mut().unwrap().fmt = 96;
    assert!(spec.packetizer(7, MTU).is_err());
    assert!(
        RtpIngestTrackEngine::from_sdp(SDPMediaType::Video, &spec.map, spec.fmtp.as_ref(), 64, GAP)
            .is_err()
    );
}

#[test]
fn declarative_fmtp_ignores_receiver_limits_but_not_ssrc_specific_parameter_sets() {
    const DECLARATION: &str = "profile-id=1;level-id=51;max-fps=3000";
    let select = |offers: &str, attrs: &str| {
        let sdp = Sdp::reader()
            .read_from(&format!(
                "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=live\r\nt=0 0\r\n\
                 m=video 0 RTP/AVP {offers}\r\na=rtpmap:117 H266/90000\r\n\
                 a=ssrc:7 cname:camera\r\n{attrs}"
            ))
            .unwrap();
        RtpTrackSpec::select(&sdp.media_description[0])
    };
    let declaration = format!("a=fmtp:117 {DECLARATION}\r\n");
    let spec = select("117", &declaration).unwrap().unwrap();
    assert_eq!(spec.map.payload_type, 117);
    assert_eq!(spec.fmtp.as_ref().unwrap().params, DECLARATION);
    let mut tx = spec.packetizer(7, MTU).unwrap();
    let mut rx = receiver(&spec);
    let key = &pictures()[0];
    let frames: Vec<_> = packetize(&mut tx, key, 0)
        .into_iter()
        .flat_map(|packet| {
            rx.push_rtp(Instant::now(), packet)
                .unwrap()
                .into_media_frames()
        })
        .collect();
    assert!(
        matches!(frames.as_slice(), [MediaFrame::VideoConfig { .. }, MediaFrame::Video {
        payload: VideoFrameUnit::Vvc { unit }, ..
    }] if unit.as_ref() == key)
    );

    let sets = RtpVvcFmtp {
        sprop_sps: vec![key.config().sps().clone()],
        sprop_pps: vec![key.config().pps().clone()],
        ..Default::default()
    };
    assert!(sets.to_declarative_video_config().unwrap().is_some());
    let source = format!("a=ssrc:7 fmtp:117 {sets}\r\n");
    for attrs in [&source, &format!("{declaration}{source}")] {
        let err = select("117", attrs).unwrap_err();
        assert!(matches!(err, RtpAdapterError::InvalidPayload(_)));
        assert!(matches!(
            find_source::<RtpError>(&err),
            Some(RtpError::VvcConfiguration("source-specific fmtp"))
        ));
        assert!(!format!("{err:?}").contains("sprop-sps"));
    }
    let fallback = select("117 118", &format!("{source}a=rtpmap:118 H266/90000\r\n"))
        .unwrap()
        .unwrap();
    assert_eq!(fallback.map.payload_type, 118);
    assert!(fallback.fmtp.is_none());
}

#[test]
fn a_lower_sdp_level_limits_both_configuration_updates_and_received_pictures() {
    let key = &pictures()[0];
    let cfg = key.config();
    let mut restriction = RtpVvcFmtp::try_from(cfg).unwrap();
    // The independent VTM SPS has two prefix bytes, profile/tier, then general_level_idc.
    // Negotiate level 2.1 instead of 3.1 while keeping the original IDR at 3.1.
    let mut data = cfg.sps().payload().to_vec();
    assert_eq!(data[3], 51);
    data[3] = 35;
    restriction.sprop_sps[0] = VvcNalUnit::try_new(cfg.sps().header(), data.into()).unwrap();
    restriction.level_id = Some(35);
    let restricted = RtpTrackSpec::negotiated(
        RtpVideoCodec::H266,
        117,
        90_000,
        None,
        Some(&restriction.to_string()),
    )
    .unwrap();
    let mut tx = restricted.packetizer(7, MTU).unwrap();
    let error = tx
        .cache_config(MediaFrame::VideoConfig {
            config: Box::new(cfg.clone().into()),
            timestamp_nano: 0,
            layer_id: None,
        })
        .unwrap_err();
    assert!(matches!(
        find_source::<RtpError>(&error),
        Some(RtpError::VvcConfiguration(_))
    ));
    assert!(!tx.has_pending());
    let mut rx = receiver(&restricted);
    let default = RtpTrackSpec::negotiated(RtpVideoCodec::H266, 117, 90_000, None, None).unwrap();
    let mut sender = default.packetizer(7, MTU).unwrap();
    let mut failures = Vec::new();
    for packet in packetize(&mut sender, key, 0) {
        let out = rx.push_rtp(Instant::now(), packet).unwrap();
        assert!(!out.inband_config_updated && out.frames.is_empty());
        failures.extend(out.rejected_packets);
    }
    assert!(matches!(
        failures.as_slice(),
        [(_, RtpError::VvcConfiguration(_))]
    ));
}

#[test]
fn three_vtm_aus_preserve_pts_and_nals_across_fragmentation_reordering_and_wrap() {
    let pictures = pictures();
    let spec = RtpTrackSpec::negotiated(RtpVideoCodec::H266, 117, 90_000, None, None).unwrap();
    let mut tx = spec.packetizer(7, MTU).unwrap();
    let mut rx = receiver(&spec);
    let now = Instant::now();
    let origin = 123_456_789;
    rx.set_timestamp_offset_ns(origin);
    let mut next_sequence = None;
    let mut rebased_seq = u16::MAX - 2;
    let mut next_unit = 90_u64;
    let mut first_ts = None;
    for (i, au) in pictures.iter().enumerate() {
        let pts = [0, 33_333_333, 66_666_667][i];
        let mut packets = packetize(&mut tx, au, 1_000_000_000 + pts);
        let timestamp = packets[0].header.timestamp;
        let ticks = (i * 3_000) as u32;
        assert_eq!(
            timestamp.wrapping_sub(*first_ts.get_or_insert(timestamp)),
            ticks
        );
        let rebased_ts = (u32::MAX - 1_499).wrapping_add(ticks);
        let total = packets.len();
        let expected: Vec<_> = (next_unit..next_unit + total as u64).collect();
        next_unit += total as u64;
        let mut picture_ends = 0;
        for (index, packet) in packets.iter_mut().enumerate() {
            let h = &mut packet.header;
            assert_eq!(h.payload_type(), 117);
            assert_eq!(h.ssrc, 7);
            assert_eq!(h.timestamp, timestamp);
            assert_eq!(h.marker, index + 1 == total);
            assert_eq!(
                h.sequence_number,
                *next_sequence.get_or_insert(h.sequence_number)
            );
            next_sequence = Some(h.sequence_number.wrapping_add(1));
            h.sequence_number = rebased_seq;
            h.timestamp = rebased_ts;
            rebased_seq = rebased_seq.wrapping_add(1);
            let raw = packet.encode_to_bytes().unwrap();
            assert!(raw.len() <= MTU);
            *packet = RtpTrivialPacket::decode_exact(raw).unwrap();
            packet.header.origins = PacketOrigins::single(expected[index]);
            if let VvcRtpPayload::Fragment(fu) = payload(packet)
                && fu.picture_end
            {
                assert!(fu.end && fu.fu_type.is_vcl());
                // VTM emits a suffix SEI after the last slice.
                assert!(!packet.header.marker);
                picture_ends += 1;
            }
        }
        if i == 0 {
            assert_eq!(picture_ends, 1);
            packets.swap(1, 2);
        }
        for (index, packet) in packets.into_iter().enumerate() {
            let out = rx.push_rtp(now, packet).unwrap();
            assert!(out.rejected_packets.is_empty() && out.rejected_units.is_empty());
            if index + 1 != total {
                assert!(out.frames.is_empty());
                continue;
            }
            assert_eq!(out.inband_config_updated, i == 0);
            assert_eq!(out.frames.len(), if i == 0 { 2 } else { 1 });
            if i == 0 {
                assert!(out.frames[0].origins.units().is_empty());
                let MediaFrame::VideoConfig {
                    config,
                    timestamp_nano,
                    ..
                } = &out.frames[0].frame
                else {
                    panic!()
                };
                assert!(
                    matches!(config.as_ref(), VideoConfig::Vvc(c) if c.as_ref() == au.config())
                );
                assert_eq!(*timestamp_nano, origin);
            }
            let item = out.frames.last().unwrap();
            assert_eq!(item.origins.units(), expected.as_slice());
            assert_eq!(item.rtp_timestamp, Some(rebased_ts));
            assert_eq!(item.packet_timestamp, Some(rebased_ts));
            assert_eq!(item.frame.is_video_key_frame(), i == 0);
            assert_eq!(
                item.frame.get_presentation_timestamp_ns(),
                origin + u64::from(ticks) * 1_000_000_000 / 90_000
            );
            assert!(
                matches!(&item.frame, MediaFrame::Video { payload: VideoFrameUnit::Vvc { unit }, .. } if unit.as_ref() == au)
            );
        }
    }
    assert_eq!(rx.last_dimensions(), Some((128, 96)));
    assert!(rx.finish().frames.is_empty());
}

#[test]
fn losing_a_middle_vcl_fragment_commits_neither_config_nor_clock_and_next_idr_recovers() {
    let key = &pictures()[0];
    let spec = RtpTrackSpec::negotiated(RtpVideoCodec::H266, 117, 90_000, None, None).unwrap();
    let mut tx = spec.packetizer(7, MTU).unwrap();
    let mut damaged = packetize(&mut tx, key, 0);
    let lost = damaged.iter().position(|packet| matches!(
        payload(packet), VvcRtpPayload::Fragment(fu) if fu.fu_type.is_vcl() && !fu.start && !fu.end
    )).unwrap();
    let missing = damaged.remove(lost);
    let recovery = packetize(&mut tx, key, 1_000_000_000);
    for abandon in [false, true] {
        let mut rx = receiver(&spec);
        let now = Instant::now();
        for packet in &damaged {
            let out = rx.push_rtp(now, packet.clone()).unwrap();
            assert!(out.frames.is_empty() && out.rejected_packets.is_empty());
        }
        assert_eq!(rx.poll_timeout(), Some(now + GAP));
        let out = if abandon {
            rx.mark_abandoned(now, &[missing.header.sequence_number])
                .unwrap()
        } else {
            rx.poll_watchdog(now + GAP).unwrap()
        };
        assert!(out.frames.is_empty() && !out.inband_config_updated);
        assert!(out.rejected_packets.iter().any(|(_, error)| matches!(
            find_source::<ReassemblyError>(error),
            Some(ReassemblyError::SequenceGap { expected, .. }) if *expected == missing.header.sequence_number
        )));
        assert_eq!(rx.last_dimensions(), None);
        assert!(rx.poll_timeout().is_none());
        assert!(
            rx.push_rtp(now + GAP, missing.clone())
                .unwrap()
                .accepted_ssrc()
                .is_none()
        );
        let frames = recovery
            .iter()
            .flat_map(|p| {
                let out = rx.push_rtp(now + GAP, p.clone()).unwrap();
                assert!(out.rejected_packets.is_empty());
                out.into_media_frames()
            })
            .collect::<Vec<_>>();
        assert!(
            matches!(frames.as_slice(), [MediaFrame::VideoConfig { .. }, MediaFrame::Video {payload: VideoFrameUnit::Vvc {unit}, ..}] if unit.as_ref() == key)
        );
        assert_eq!(frames[1].get_presentation_timestamp_ns(), 0);
    }
}

#[test]
fn losing_an_aps_prefix_after_a_marker_requires_a_self_contained_idr() {
    let pictures = pictures();
    let key = pictures[0].clone().into_nals();
    let mut delta = pictures[1].clone().into_nals();
    // VTM's first prefix APS is LMCS 0. Replace its contents under the same
    // ID, so that using the cached APS would silently decode a different picture.
    let mut data = key[3].payload().to_vec();
    *data.last_mut().unwrap() ^= 4;
    let replacement = VvcNalUnit::try_new(key[3].header(), data.into()).unwrap();
    assert_eq!(replacement.parameter_set_id(), Some(0));
    assert_eq!(
        replacement.header().nal_unit_type,
        VvcNaluType::PrefixApsNut
    );
    delta.insert(1, replacement.clone());
    let changed =
        VvcAccessUnit::try_new(Some(pictures[0].config().clone()), delta.clone()).unwrap();
    assert!(changed.config().aps().contains(&replacement));
    assert_ne!(changed.config(), pictures[0].config());

    let spec = RtpTrackSpec::negotiated(RtpVideoCodec::H266, 117, 90_000, None, None).unwrap();
    let ap = |seq, timestamp, marker, nals: &[VvcNalUnit]| {
        let header = RtpHeaderBuilder::new(spec.map.payload_type.try_into().unwrap())
            .ssrc(7)
            .sequence_number(seq)
            .timestamp(timestamp)
            .build();
        let [mut packet]: [RtpTrivialPacket; 1] = VvcPacketizer::default()
            .packetize(&header, 1400, nals)
            .unwrap()
            .try_into()
            .unwrap();
        assert!(matches!(payload(&packet), VvcRtpPayload::Aggregation(_)));
        packet.header.marker = marker;
        packet
    };
    let now = Instant::now();
    let start = |rx: &mut RtpIngestTrackEngine| {
        let initial = rx.push_rtp(now, ap(1, 3_000, true, &key)).unwrap();
        assert_eq!(initial.frames.len(), 2);
        let waiting = rx.push_rtp(now, ap(3, 6_000, true, &delta[2..])).unwrap();
        assert!(waiting.frames.is_empty() && waiting.rejected_packets.is_empty());
        assert_eq!(rx.poll_timeout(), Some(now + GAP));
    };
    let missing = ap(2, 6_000, false, &delta[..2]);
    // A repair before the deadline still reaches the very same assembly window.
    let mut repaired = receiver(&spec);
    start(&mut repaired);
    let delivered = repaired.push_rtp(now, missing.clone()).unwrap();
    assert!(delivered.inband_config_updated);
    assert!(matches!(delivered.into_media_frames().as_slice(),
        [MediaFrame::VideoConfig { .. }, MediaFrame::Video { payload: VideoFrameUnit::Vvc {unit}, .. }]
        if unit.as_ref() == &changed));
    for abandon in [false, true] {
        let mut rx = receiver(&spec);
        start(&mut rx);
        let out = if abandon {
            rx.mark_abandoned(now, &[2]).unwrap()
        } else {
            rx.poll_watchdog(now + GAP).unwrap()
        };
        assert!(out.frames.is_empty() && !out.inband_config_updated);
        assert!(out.rejected_packets.iter().any(|(_, error)| matches!(
            find_source::<ReassemblyError>(error),
            Some(ReassemblyError::SequenceGap {
                expected: 2,
                received: 3
            })
        )));
        assert!(rx.poll_timeout().is_none());
        let later = now + GAP;
        assert!(
            rx.push_rtp(later, missing.clone())
                .unwrap()
                .accepted_ssrc()
                .is_none()
        );
        let dependent = rx
            .push_rtp(later, ap(4, 9_000, true, &pictures[2].clone().into_nals()))
            .unwrap();
        assert!(dependent.frames.is_empty() && !dependent.rejected_packets.is_empty());
        // A nominal IDR missing its parameter sets cannot clear recovery.
        let bare = rx.push_rtp(later, ap(5, 12_000, true, &key[5..])).unwrap();
        assert!(bare.frames.is_empty() && !bare.rejected_packets.is_empty());
        let recovered = rx.push_rtp(later, ap(6, 15_000, true, &key)).unwrap();
        assert!(recovered.rejected_packets.is_empty());
        let video = &recovered.frames.last().unwrap().frame;
        assert_eq!(video.get_presentation_timestamp_ns(), 133_333_333);
        assert!(matches!(video, MediaFrame::Video {
            payload: VideoFrameUnit::Vvc { unit }, ..
        } if unit.as_ref() == &pictures[0]));
    }
}

#[test]
fn suffix_aps_is_inherited_only_after_the_whole_picture_has_been_handed_off() {
    let mut source = pictures().into_iter();
    let mut first = source.next().unwrap().into_nals();
    let suffix = VvcNalUnit::try_new(
        VvcNaluHeader::new(VvcNaluType::SuffixApsNut),
        first[3].payload().clone(),
    )
    .unwrap();
    first.push(suffix.clone());
    let first = VvcAccessUnit::try_new(None, first).unwrap();
    let second = VvcAccessUnit::try_new(
        Some(first.config_after_picture().unwrap()),
        source.next().unwrap().into_nals(),
    )
    .unwrap();
    assert!(!first.config().aps().contains(&suffix));
    assert!(second.config().aps().contains(&suffix));
    let spec = RtpTrackSpec::negotiated(RtpVideoCodec::H266, 117, 90_000, None, None).unwrap();
    for partial in [false, true] {
        let mut tx = spec.packetizer(7, MTU).unwrap();
        let mut next = tx.alloc_sequence().wrapping_add(1);
        tx.begin_frame(picture(&first, 0)).unwrap();
        if partial {
            let packet = tx.take_batch(1, MTU).unwrap().packets.remove(0);
            assert_eq!(packet.header.sequence_number, next);
            assert!(!packet.header.marker);
            next = next.wrapping_add(1);
        }
        assert!(tx.has_pending());
        tx.cancel_pending();
        let err = tx.begin_frame(picture(&second, 33_333_333)).unwrap_err();
        assert!(matches!(
            find_source::<RtpError>(&err),
            Some(RtpError::VvcConfiguration(_))
        ));
        assert!(!tx.has_pending());

        let mut rx = receiver(&spec);
        for (index, au) in [&first, &second].into_iter().enumerate() {
            // A retryable byte budget and cancellation with no pending picture
            // must leave the preceding, fully delivered suffix APS intact.
            let packets = packetize(&mut tx, au, 1_000_000_000 + index as u64 * 33_333_333);
            tx.cancel_pending();
            let mut frames = Vec::new();
            for packet in packets {
                assert_eq!(packet.header.sequence_number, next);
                next = next.wrapping_add(1);
                let out = rx.push_rtp(Instant::now(), packet).unwrap();
                assert!(out.rejected_packets.is_empty());
                frames.extend(out.into_media_frames());
            }
            assert!(matches!(frames.as_slice(),
                [MediaFrame::VideoConfig { config, timestamp_nano, .. },
                 MediaFrame::Video {payload: VideoFrameUnit::Vvc {unit}, ..}]
                if matches!(config.as_ref(), VideoConfig::Vvc(c) if c.as_ref() == au.config())
                    && *timestamp_nano == index as u64 * 33_333_333 && unit.as_ref() == au
            ));
        }
    }
}

#[test]
fn a_new_ssrc_cannot_reuse_parameter_sets_from_the_previous_source() {
    let pictures = pictures();
    let spec = RtpTrackSpec::negotiated(RtpVideoCodec::H266, 117, 90_000, None, None).unwrap();
    let mut rx = receiver(&spec);
    let now = Instant::now();
    let sender = VvcPacketizer::try_new(VvcDonMode::InOrder).unwrap();
    let packet = |ssrc, seq, picture: &VvcAccessUnit| {
        let header = RtpHeaderBuilder::new(spec.map.payload_type.try_into().unwrap())
            .ssrc(ssrc)
            .sequence_number(seq)
            .timestamp(u32::from(seq) * 3_000)
            .build();
        let [packet]: [RtpTrivialPacket; 1] = sender
            .packetize(&header, 1400, &picture.clone().into_nals())
            .unwrap()
            .try_into()
            .unwrap();
        packet
    };
    let first = rx.push_rtp(now, packet(7, 1, &pictures[0])).unwrap();
    assert_eq!(first.frames.len(), 2);
    let second = rx.push_rtp(now, packet(7, 2, &pictures[1])).unwrap();
    assert_eq!(second.frames.len(), 1);
    let previous_pts = second.frames[0].frame.get_presentation_timestamp_ns();
    let missing_sets = rx.push_rtp(now, packet(8, 1, &pictures[1])).unwrap();
    assert_eq!(missing_sets.accepted_ssrc(), Some(8));
    assert!(missing_sets.frames.is_empty() && !missing_sets.rejected_packets.is_empty());
    assert!(rx.last_dimensions().is_none());
    let late = rx.push_rtp(now, packet(7, 3, &pictures[2])).unwrap();
    assert!(late.accepted_ssrc().is_none() && late.frames.is_empty());
    let recovered = rx.push_rtp(now, packet(8, 2, &pictures[0])).unwrap();
    assert!(recovered.inband_config_updated);
    assert_eq!(recovered.frames.len(), 2);
    assert_eq!(
        recovered.frames[0].frame.get_presentation_timestamp_ns(),
        previous_pts
    );
    assert_eq!(
        recovered.frames[1].frame.get_presentation_timestamp_ns(),
        previous_pts
    );
}

#[test]
fn sdp_parameter_sets_can_bootstrap_an_idr_with_in_band_aps() {
    let key = &pictures()[0];
    let cfg = key.config();
    let media = RtpMediaParameters::from_video_config(&cfg.clone().into()).unwrap();
    assert_eq!(media.rtpmap.encoding_name, "H266");
    assert_eq!(media.rtpmap.payload_type, 108);
    assert_eq!(media.rtpmap.clock_rate, 90_000);
    let fmtp = media.fmtp.unwrap();
    let supplied = fmtp
        .params
        .parse::<RtpVvcFmtp>()
        .unwrap()
        .to_video_config()
        .unwrap()
        .unwrap();
    assert_eq!(supplied.vps(), cfg.vps());
    assert_eq!(supplied.sps(), cfg.sps());
    assert_eq!(supplied.pps(), cfg.pps());
    assert!(supplied.aps().is_empty());
    assert_eq!(cfg.aps().len(), 2);
    let nals = key
        .units()
        .iter()
        .filter(|(nal, _)| nal != cfg.sps() && nal != cfg.pps())
        .map(|(nal, _)| nal.clone())
        .collect::<Vec<_>>();
    let header = RtpHeaderBuilder::new(media.rtpmap.payload_type.try_into().unwrap())
        .ssrc(7)
        .sequence_number(1)
        .timestamp(3_000)
        .build();
    let aggregate = |units: &[VvcNalUnit]| {
        let mut packets = VvcPacketizer::try_new(VvcDonMode::InOrder)
            .unwrap()
            .packetize(&header, 1400, units)
            .unwrap();
        assert_eq!(packets.len(), 1);
        let packet = packets.pop().unwrap();
        assert!(matches!(payload(&packet), VvcRtpPayload::Aggregation(_)));
        packet
    };
    let full = key
        .units()
        .iter()
        .map(|(n, _)| n.clone())
        .collect::<Vec<_>>();
    let now = Instant::now();
    for (signalled, abandon, first) in [
        (false, false, &nals),
        (true, false, &nals),
        (true, true, &nals),
        (true, false, &full),
        (true, true, &full),
    ] {
        let mut rx = RtpIngestTrackEngine::from_sdp(
            SDPMediaType::Video,
            &media.rtpmap,
            signalled.then_some(&fmtp),
            64,
            GAP,
        )
        .unwrap();
        let out = rx.push_rtp(now, aggregate(first)).unwrap();
        if !signalled {
            assert!(out.frames.is_empty() && !out.rejected_packets.is_empty());
            continue;
        }
        assert!(out.rejected_packets.is_empty());
        let frames = out.into_media_frames();
        let [
            MediaFrame::VideoConfig { config, .. },
            MediaFrame::Video {
                payload: VideoFrameUnit::Vvc { unit },
                ..
            },
        ] = frames.as_slice()
        else {
            panic!()
        };
        assert!(matches!(config.as_ref(), VideoConfig::Vvc(c) if c.as_ref() == cfg));
        assert_eq!(unit.config(), cfg);
        assert_eq!(unit.units().len(), first.len());

        // After loss the original SDP still supplies SPS/PPS. This IDR carries
        // both APS itself and does not need any in-band state from sequence 1.
        let mut next = aggregate(&nals);
        next.header.sequence_number = 3;
        next.header.timestamp = 9_000;
        assert!(rx.push_rtp(now, next).unwrap().frames.is_empty());
        assert_eq!(rx.poll_timeout(), Some(now + GAP));
        let out = if abandon {
            rx.mark_abandoned(now, &[2]).unwrap()
        } else {
            rx.poll_watchdog(now + GAP).unwrap()
        };
        assert!(out.rejected_packets.is_empty() && !out.inband_config_updated);
        assert!(rx.poll_timeout().is_none());
        let recovered = out.into_media_frames();
        let [
            MediaFrame::Video {
                payload: VideoFrameUnit::Vvc { unit: refreshed },
                ..
            },
        ] = recovered.as_slice()
        else {
            panic!()
        };
        assert_eq!(refreshed.config(), unit.config());
        assert!(refreshed.units().iter().map(|(nal, _)| nal).eq(&nals));
        assert!(!refreshed.follows(&unit.position()));
        assert_eq!(recovered[0].get_presentation_timestamp_ns(), 66_666_666);
    }
}
