//! Sampling timestamps survive SPS changes even when decode order changes.
use super::*;
use bytes::BytesMut;
use mpegts_adapter::{MpegTsMuxer, ns_to_ticks_mod33};
use rtp_adapter::engine::RtpIngestFrame;

const K1: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-bi-amvp.vvc");
const K4: &[u8] = include_bytes!("../../../../codec/vvc/tests/vvenc-cra.vvc");
const BASE: u32 = u32::MAX - 15_000;

fn receive(source: &[(&VvcAccessUnit, u32)], don: bool) -> (Vec<RtpIngestFrame>, Vec<RtpError>) {
    let fmtp = if don {
        "sprop-sublayer-id=5;sprop-max-don-diff=1;sprop-depack-buf-bytes=65536"
    } else {
        "sprop-sublayer-id=5"
    };
    let spec = RtpTrackSpec::negotiated(RtpVideoCodec::H266, 117, 90_000, Some(fmtp)).unwrap();
    let mut tx = spec.packetizer(7, MTU).unwrap();
    let mut rx = receiver(&spec);
    rx.enable_packet_lineage();
    let mut frames = Vec::new();
    let mut rejected = Vec::new();
    let mut wire = std::collections::BTreeMap::new();
    let mut collect = |out: rtp_adapter::engine::RtpIngestOutput| {
        frames.extend(out.frames);
        rejected.extend(out.rejected_packets.into_iter().map(|(_, e)| e));
        assert!(out.rejected_units.is_empty());
        out.more
    };
    for &(au, ts) in source {
        for mut packet in packetize(&mut tx, au, 0) {
            packet.header.timestamp = BASE.wrapping_add(ts);
            wire.insert(packet.header.sequence_number, packet.header.timestamp);
            let mut out = rx.push_rtp(Instant::now(), packet).unwrap();
            while collect(out) {
                out = rx.poll_watchdog(Instant::now()).unwrap();
            }
        }
    }
    while collect(rx.finish()) {}
    assert!(rx.finish().frames.is_empty());
    for frame in &frames {
        assert_eq!(frame.packet_timestamp, frame.rtp_timestamp);
        if !don {
            continue;
        }
        let members = frame.packet_sequences.as_deref().unwrap();
        assert!(
            !members.is_empty()
                && members
                    .iter()
                    .all(|s| Some(wire[s]) == frame.packet_timestamp)
        );
    }
    (frames, rejected)
}

fn stream(units: &[VvcAccessUnit], base: u32) -> impl Iterator<Item = (&VvcAccessUnit, u32)> {
    units.iter().map(move |u| {
        (
            u,
            base + u32::from(u.picture_header().ph_pic_order_cnt_lsb) * 3000,
        )
    })
}

fn mux(frames: &[RtpIngestFrame]) {
    let mut mux = MpegTsMuxer::new(Default::default()).unwrap();
    let mut bytes = BytesMut::new();
    for f in frames {
        mux.push_frame(&f.frame, &mut bytes).unwrap();
    }
    assert!(!bytes.is_empty());
}

#[test]
fn growing_the_reorder_window_retains_the_same_wrapped_presentation_clock() {
    for (head, delay) in [(pictures(), 0), (assemble(K1), 6000)] {
        for (tail, hrd) in [(assemble(VVENC_B), true), (assemble(K4), false)] {
            for gap in [0, 90_000, 450_000] {
                let source: Vec<_> = stream(&head, 0).chain(stream(&tail, 9000 + gap)).collect();
                for don in [false, true] {
                    let (frames, errors) = receive(&source, don);
                    assert!(errors.is_empty(), "{errors:?}");
                    let mut video = frames.iter().filter(|f| !f.frame.is_sequence_header());
                    let mut previous = None;
                    for (_, ts) in &source {
                        let frame = video.next().unwrap();
                        assert_eq!(frame.rtp_timestamp, Some(BASE.wrapping_add(*ts)));
                        let dts = frame.frame.get_decode_timestamp_ns();
                        let pts = frame.frame.get_presentation_timestamp_ns();
                        assert_eq!(pts, u64::from(ts + delay) * 1_000_000_000 / 90_000);
                        assert!(dts <= pts && previous.is_none_or(|last| dts > last));
                        previous = Some(dts);
                    }
                    assert!(video.next().is_none());
                    // The first VTM stream has HRD limits and these intervals
                    // leave enough time for the VVenC transport buffer.
                    if delay == 0 && gap > 0 && hrd {
                        mux(&frames);
                    }
                }
            }
        }
    }
}

#[test]
fn shrinking_the_window_enforces_the_new_sps_on_the_very_next_picture() {
    let head = assemble(VVENC_B);
    let tail = pictures();
    for n in [2, head.len()] {
        let mut src: Vec<_> = stream(&head[..n], 0).collect();
        src.extend([(&tail[0], 45_000), (&tail[1], 39_000), (&tail[2], 42_000)]);
        let (frames, errors) = receive(&src, false);
        assert!(matches!(
            errors.as_slice(),
            [
                RtpError::VvcPresentationTime,
                RtpError::VvcClockNeedsRefresh
            ]
        ));
        assert_eq!(
            frames
                .iter()
                .filter(|f| !f.frame.is_sequence_header())
                .count(),
            n + 1
        );
    }
}

#[test]
fn a_short_ssrc_and_its_reordered_replacement_can_share_the_program_clock() {
    let src = assemble(VVENC_B);
    let spec = declared_track(&RtpVvcFmtp::default());
    for send_bye in [false, true] {
        let mut rx = receiver(&spec);
        let mut frames = Vec::new();
        for (ssrc, units) in [(7, &src[..1]), (8, &src[..])] {
            let mut tx = spec.packetizer(ssrc, MTU).unwrap();
            for (unit, ts) in stream(units, 0) {
                for mut pkt in packetize(&mut tx, unit, 0) {
                    pkt.header.timestamp = ts;
                    let mut out = rx.push_rtp(Instant::now(), pkt).unwrap();
                    loop {
                        assert!(out.rejected_packets.is_empty());
                        frames.extend(out.frames);
                        if !out.more {
                            break;
                        }
                        out = rx.poll_watchdog(Instant::now()).unwrap();
                    }
                }
            }
            if ssrc == 7 && send_bye {
                frames.extend(rx.on_rtcp_bye(Instant::now(), &bye(ssrc)).unwrap().frames);
            }
        }
        frames.extend(rx.finish().frames);
        let video: Vec<_> = frames
            .iter()
            .filter(|f| !f.frame.is_sequence_header())
            .collect();
        assert_eq!(video.len(), src.len() + 1);
        assert_eq!(
            ns_to_ticks_mod33(video[1].frame.get_decode_timestamp_ns(), 0).get(),
            3000
        );
        mux(&frames);
    }
}

#[test]
fn a_too_short_growth_interval_drains_only_the_valid_prefix() {
    let head = pictures();
    let tail = assemble(VVENC_B);
    // Two decode instants fit before the earliest presentation at tick 4.
    // The third picture at tick 2 leaves no room for three distinct DTSs.
    let source = [
        (&head[0], 0),
        (&tail[0], 8),
        (&tail[1], 4),
        (&tail[2], 2),
        (&tail[3], 1),
    ];
    for don in [false, true] {
        let (frames, errors) = receive(&source, don);
        assert!(matches!(
            errors.as_slice(),
            [
                RtpError::VvcPresentationTime,
                RtpError::VvcClockNeedsRefresh
            ]
        ));
        let ticks: Vec<_> = frames
            .iter()
            .map(|f| {
                (
                    f.frame.is_sequence_header(),
                    f.packet_timestamp.unwrap().wrapping_sub(BASE),
                    ns_to_ticks_mod33(f.frame.get_decode_timestamp_ns(), 0).get(),
                )
            })
            .collect();
        assert_eq!(
            ticks,
            [
                (true, 0, 0),
                (false, 0, 0),
                (true, 8, 2),
                (false, 8, 2),
                (false, 4, 4)
            ]
        );
    }
}
