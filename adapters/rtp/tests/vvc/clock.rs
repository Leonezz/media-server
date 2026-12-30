//! Sampling timestamps survive SPS changes even when decode order changes.
use super::*;
use bytes::BytesMut;
use mpegts_adapter::{
    DemuxTraceEvent, MpegTsDemuxConfig, MpegTsMuxer, MpegTsStreamDemuxEngine, ns_to_ticks_mod33,
};
use rtp_adapter::engine::RtpIngestFrame;

const K1: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-bi-amvp.vvc");
const K4: &[u8] = include_bytes!("../../../../codec/vvc/tests/vvenc-cra.vvc");
const BASE: u32 = u32::MAX - 15_000;

fn receive(source: &[(&VvcAccessUnit, u32)], don: bool) -> (Vec<RtpIngestFrame>, Vec<RtpError>) {
    receive_at(source, don, 5)
}

fn timed_track(tid: u8, don: bool) -> RtpTrackSpec {
    let mut fmtp = format!("sprop-sublayer-id={tid}");
    if don {
        fmtp.push_str(";sprop-max-don-diff=1;sprop-depack-buf-bytes=65536");
    }
    RtpTrackSpec::negotiated(RtpVideoCodec::H266, 117, 90_000, None, Some(&fmtp)).unwrap()
}

fn receive_at(
    source: &[(&VvcAccessUnit, u32)],
    don: bool,
    tid: u8,
) -> (Vec<RtpIngestFrame>, Vec<RtpError>) {
    let spec = timed_track(tid, don);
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

fn mux(frames: &[RtpIngestFrame]) -> BytesMut {
    let mut mux = MpegTsMuxer::new(Default::default()).unwrap();
    let mut bytes = BytesMut::new();
    for f in frames {
        mux.push_frame(&f.frame, &mut bytes).unwrap();
    }
    assert!(!bytes.is_empty());
    bytes
}

const TIMED: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-hrd-6.vvc");
#[path = "../../../../codec/vvc/tests/support/hrd.rs"]
mod hrd;
const TIMED_T2: &[u8] = &hrd::corrected_t2();

#[test]
fn rtp_uses_the_bound_removal_schedule_for_vvc_decode_time() {
    for (data, display, step) in [
        (TIMED, &[4, 8, 6, 5, 7, 9][..], 1),
        // OPI selects T2. Removals advance by four ticks even as the
        // output delays change across the second BP.
        (TIMED_T2, &[8, 24, 16, 12, 20, 40, 35, 31, 39, 47][..], 4),
    ] {
        let units = assemble(data);
        let source = units
            .iter()
            .zip(display)
            .map(|(u, &t)| (u, t * 3000))
            .collect::<Vec<_>>();
        let tid = units[0].operating_point().highest_tid();
        for don in [false, true] {
            let (short, errors) = receive_at(&source[..1], don, tid);
            assert!(errors.is_empty(), "{errors:?}");
            let (frames, errors) = receive_at(&source, don, tid);
            assert!(errors.is_empty(), "{errors:?}");
            assert_eq!(short.len(), 2);
            assert!(short[0].frame.is_sequence_header());
            assert_eq!(short[0].frame.get_decode_timestamp_ns(), 0);
            assert_eq!(short[1].frame.get_decode_timestamp_ns(), 0);
            assert_eq!(
                short[1].frame.get_presentation_timestamp_ns(),
                frames[1].frame.get_presentation_timestamp_ns()
            );
            let mut video = frames.iter().filter(|f| !f.frame.is_sequence_header());
            for (i, &pts) in display.iter().enumerate() {
                let f = video.next().unwrap();
                assert_eq!(
                    ns_to_ticks_mod33(f.frame.get_decode_timestamp_ns(), 0).get(),
                    i as u64 * step * 3000
                );
                assert_eq!(
                    ns_to_ticks_mod33(f.frame.get_presentation_timestamp_ns(), 0).get(),
                    u64::from(pts) * 3000
                );
                assert_eq!(f.rtp_timestamp, Some(BASE.wrapping_add(pts * 3000)));
            }
            assert!(video.next().is_none());
            mux(&frames);
        }
    }
}

#[test]
fn low_delay_vvc_uses_actual_removal_across_the_rtp_wrap() {
    let units = assemble(include_bytes!(
        "../../../../codec/vvc/tests/vtm-hrd-low-delay.vvc"
    ));
    // One 600 Hz tick spans 150 RTP samples. At 128 kbit/s the first
    // 106 + 135 Type I bytes arrive one byte past AU 1's nominal removal.
    // Only AU 1 slips. AU 2 instead has one tick of DPB output delay.
    const TICK: u32 = 150;
    const START: u32 = u32::MAX - 3 * TICK;
    let times = [(0, 0), (4, 4), (6, 7), (9, 9), (12, 12), (15, 15), (18, 18)];
    assert_eq!(units.len(), times.len());
    // receive_at adds BASE to each relative sampling time.
    let source = units
        .iter()
        .zip(times.map(|(_, pts)| START - BASE + pts * TICK))
        .collect::<Vec<_>>();
    for don in [false, true] {
        let (frames, errors) = receive_at(&source, don, 0);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(frames[0].frame.is_sequence_header());
        let mut pictures = frames.iter().filter(|f| !f.frame.is_sequence_header());
        for (dts, pts) in times {
            let f = pictures.next().unwrap();
            assert_eq!(f.rtp_timestamp, Some(START.wrapping_add(pts * TICK)));
            assert_eq!(
                ns_to_ticks_mod33(f.frame.get_decode_timestamp_ns(), 0).get(),
                u64::from(dts * TICK)
            );
            assert_eq!(
                ns_to_ticks_mod33(f.frame.get_presentation_timestamp_ns(), 0).get(),
                u64::from(pts * TICK)
            );
        }
        assert!(pictures.next().is_none());
        // PES keeps the nominal times across this handoff. The TS
        // reader restores the decoder times before another RTP sender
        // samples the media clock (RFC 9328 §4.1).
        let bytes = mux(&frames);
        let mut ts = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
            strict_eof: true,
            ..Default::default()
        });
        let mut tx = timed_track(0, don).packetizer(7, MTU).unwrap();
        let mut pictures = Vec::new();
        let mut collect = |event: DemuxTraceEvent<'_>| {
            if let DemuxTraceEvent::Frame(f) = event {
                if f.frame.is_sequence_header() {
                    tx.cache_config(f.frame).unwrap();
                } else {
                    pictures.push(f);
                }
            }
        };
        ts.push_bytes_traced(&bytes, &mut collect).unwrap();
        ts.finish_eof_traced(&mut collect).unwrap();
        assert_eq!(pictures.len(), times.len());
        let mut first = None;
        for (i, (picture, (dts, pts))) in pictures.into_iter().zip(times).enumerate() {
            let nominal = i as u64 * 3 * u64::from(TICK);
            assert_eq!(picture.dts_ticks_rel, nominal);
            assert_eq!(
                picture.pts_ticks_rel,
                nominal + u64::from(i == 2) * u64::from(TICK)
            );
            assert_eq!(
                ns_to_ticks_mod33(picture.frame.get_decode_timestamp_ns(), 0).get(),
                u64::from(dts * TICK)
            );
            let stamp = picture.frame.get_presentation_timestamp_ns();
            tx.begin_frame(picture.frame).unwrap();
            let packets = take_packets(&mut tx, usize::MAX, usize::MAX, Some(stamp));
            let base = *first.get_or_insert(packets[0].header.timestamp);
            assert!(
                packets
                    .iter()
                    .all(|p| p.header.timestamp.wrapping_sub(base) == pts * TICK)
            );
        }
    }
}

#[test]
fn a_change_of_hrd_sublayer_preserves_the_rtp_epoch_during_repriming() {
    let units = assemble(TIMED_T2);
    let display = [8, 24, 16, 12, 20, 40, 35, 31, 39, 47];
    let source = units
        .iter()
        .zip(display.map(|t| t * 3000))
        .collect::<Vec<_>>();
    for don in [false, true] {
        // This SDP allows T4. Only the first CVS explicitly selects
        // T2 in its first AU, so its delay predictor cannot continue.
        let (frames, errors) = receive_at(&source, don, 4);
        assert!(errors.is_empty(), "{errors:?}");
        let mut last = None;
        let mut video = frames.iter().filter(|f| !f.frame.is_sequence_header());
        for (i, t) in display.into_iter().enumerate() {
            let f = &video.next().unwrap().frame;
            let MediaFrame::Video {
                payload: VideoFrameUnit::Vvc { unit },
                ..
            } = f
            else {
                unreachable!()
            };
            assert_eq!(
                unit.operating_point().highest_tid(),
                if i < 5 { 2 } else { 4 }
            );
            let dt = ns_to_ticks_mod33(f.get_decode_timestamp_ns(), 0).get();
            let pt = ns_to_ticks_mod33(f.get_presentation_timestamp_ns(), 0).get();
            assert!(last.is_none_or(|v| v < dt) && dt <= pt);
            assert_eq!(pt, u64::from(t) * 3000);
            last = Some(dt);
        }
        assert!(video.next().is_none());
    }
}

#[test]
fn hrd_does_not_replace_the_rtp_sampling_instant_or_hide_a_duplicate() {
    let units = assemble(TIMED);
    for don in [false, true] {
        let mut source: Vec<_> = units
            .iter()
            .zip([0, 12007, 6000, 3000, 9000, 15000])
            .collect();
        let (frames, errors) = receive(&source, don);
        assert!(errors.is_empty(), "{errors:?}");
        let stamps = frames
            .iter()
            .filter(|f| !f.frame.is_sequence_header())
            .map(|f| {
                (
                    ns_to_ticks_mod33(f.frame.get_decode_timestamp_ns(), 0).get(),
                    ns_to_ticks_mod33(f.frame.get_presentation_timestamp_ns(), 0).get(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            stamps,
            [
                (0, 12000),
                (3000, 24007),
                (6000, 18000),
                (9000, 15000),
                (12000, 21000),
                (15000, 27000)
            ]
        );
        // No shift of the RTP epoch, and no use of PT to paper over an
        // incorrect timestamp when a recording format checks the pair.
        let mut mux = MpegTsMuxer::new(Default::default()).unwrap();
        let mut bytes = BytesMut::new();
        for frame in &frames[..2] {
            mux.push_frame(&frame.frame, &mut bytes).unwrap();
        }
        assert!(mux.push_frame(&frames[2].frame, &mut bytes).is_err());
        source[4].1 = 0;
        let (prefix, errors) = receive(&source[..5], don);
        assert!(
            matches!(errors.as_slice(), [RtpError::VvcPresentationTime]),
            "{errors:?}"
        );
        assert_eq!(
            prefix
                .iter()
                .filter(|f| !f.frame.is_sequence_header())
                .count(),
            4
        );
    }
}

#[test]
fn an_rtp_pause_or_a_missing_pt_releases_the_remaining_sampling_instants() {
    let intact = assemble(TIMED);
    let stream = VvcAnnexB::decode_exact(Bytes::from_static(TIMED)).unwrap();
    let mut reader = VvcAccessUnitAssembler::default();
    let mut missing = Vec::new();
    for record in stream.units() {
        // Remove the final PT, as in the codec's removal-clock regression.
        if record.nal_range.start != 1159 {
            missing.extend(reader.push(record.nal.clone(), ()).unwrap());
        }
    }
    missing.extend(reader.finish().unwrap());
    assert_eq!(missing.len(), intact.len());
    for (units, pause) in [(&intact, 900_000u32), (&missing, 0)] {
        let mut display = [0, 12000, 6000, 3000, 9000, 15000];
        for t in &mut display[1..] {
            *t += pause;
        }
        let source: Vec<_> = units.iter().zip(display).collect();
        for don in [true, false] {
            let (frames, errors) = receive(&source, don);
            assert!(errors.is_empty(), "{errors:?}");
            let video: Vec<_> = frames
                .iter()
                .filter(|f| !f.frame.is_sequence_header())
                .map(|f| &f.frame)
                .collect();
            assert_eq!(video.len(), units.len());
            for (f, t) in video.iter().zip(display) {
                assert_eq!(
                    ns_to_ticks_mod33(f.get_presentation_timestamp_ns(), 0).get(),
                    12000 + u64::from(t)
                );
            }
            // Releasing K samples eventually consumes the pause. Continuing
            // the nominal clock here would keep DTS ten seconds behind.
            assert_eq!(
                ns_to_ticks_mod33(video[5].get_decode_timestamp_ns(), 0).get(),
                15000 + u64::from(pause)
            );
        }
    }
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

fn switch_ssrc(
    first: &VvcAccessUnit,
    next: &[(&VvcAccessUnit, u32)],
    send_bye: bool,
) -> Vec<RtpIngestFrame> {
    let spec = declared_track(&RtpVvcFmtp::default());
    let mut rx = receiver(&spec);
    let mut frames = Vec::new();
    for (ssrc, units) in [(7, &[(first, 0)][..]), (8, next)] {
        let mut tx = spec.packetizer(ssrc, MTU).unwrap();
        for &(unit, ts) in units {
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
    frames
}

#[test]
fn timed_replacement_reserves_one_removal_interval_after_either_kind_of_source() {
    let units = assemble(TIMED);
    let next: Vec<_> = units
        .iter()
        .zip([0, 12000, 6000, 3000, 9000, 15000])
        .collect();
    for first in [&pictures()[0], &assemble(VVENC_B)[0]] {
        for send_bye in [false, true] {
            let frames = switch_ssrc(first, &next, send_bye);
            let video: Vec<_> = frames
                .iter()
                .filter(|f| !f.frame.is_sequence_header())
                .map(|f| {
                    (
                        ns_to_ticks_mod33(f.frame.get_decode_timestamp_ns(), 0).get(),
                        ns_to_ticks_mod33(f.frame.get_presentation_timestamp_ns(), 0).get(),
                    )
                })
                .collect();
            assert_eq!(video.len(), next.len() + 1);
            assert_eq!(video[0], (0, 0));
            assert_eq!(video[1], (3000, 15000));
            mux(&frames);
        }
    }
}

#[test]
fn a_short_ssrc_and_its_reordered_replacement_can_share_the_program_clock() {
    let src = assemble(VVENC_B);
    let next = stream(&src, 0).collect::<Vec<_>>();
    for send_bye in [false, true] {
        let frames = switch_ssrc(&src[0], &next, send_bye);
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

#[test]
fn interleaved_audio_and_reordered_vvc_preserve_a_muxable_program_clock() {
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
    use codec_common::audio::{
        AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate,
    };

    let source = assemble(VVENC_B);
    for fps in [24_u64, 25, 30] {
        for (config, samples, payload) in [
            (
                AudioConfig::Opus(Default::default()),
                960_u64,
                Bytes::from_static(&[0xf8, 0xff, 0xfe]),
            ),
            (
                AudioConfig::AAC(Box::new(AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap())),
                1024,
                Bytes::from_static(&[0x21, 0x10, 0x05, 0x00]),
            ),
        ] {
            let codec = AudioCodecCommon::from(&config);
            let params = RtpMediaParameters::from_audio_config(&config).unwrap();
            let mut audio_tx =
                RtpEgressTrackEngine::from_sdp(8, &params.rtpmap, params.fmtp.as_ref(), 1200)
                    .unwrap();
            let mut audio_rx = RtpIngestTrackEngine::from_sdp(
                SDPMediaType::Audio,
                &params.rtpmap,
                params.fmtp.as_ref(),
                64,
                GAP,
            )
            .unwrap();
            let spec = declared_track(&RtpVvcFmtp::default());
            let mut video_tx = spec.packetizer(7, MTU).unwrap();
            let mut video_rx = receiver(&spec);
            let mut join = rtp_adapter::engine::RtpAvInterleave::<()>::default();
            join.add_track(&audio_rx);
            join.add_track(&video_rx);
            let now = Instant::now();
            let mut frames = Vec::new();
            let stamp = |f: &MediaFrame| {
                (
                    f.is_video(),
                    f.is_sequence_header(),
                    f.get_decode_timestamp_ns(),
                    f.get_presentation_timestamp_ns(),
                )
            };
            let mut original = Vec::new();
            let mut receive =
                |when: u64, track: &mut RtpIngestTrackEngine, packet: Option<RtpTrivialPacket>| {
                    let now = now + Duration::from_nanos(when);
                    let eof = packet.is_none();
                    let mut out = match packet {
                        Some(packet) => track.push_rtp(now, packet).unwrap(),
                        None => track.finish(),
                    };
                    loop {
                        assert!(out.rejected_packets.is_empty() && out.rejected_units.is_empty());
                        original.extend(out.frames.iter().map(|f| stamp(&f.frame)));
                        join.begin_batch(track, &out);
                        for item in out.frames {
                            join.push(now, item.frame, (), 0, |_, frame, ()| frames.push(frame));
                        }
                        join.end_batch(track, out.more, |_, frame, ()| frames.push(frame));
                        if !out.more {
                            break;
                        }
                        out = if eof {
                            track.finish()
                        } else {
                            track.resume_batch(now).unwrap()
                        };
                    }
                };
            let mut audio_sample = 0u64;
            for (i, unit) in source.iter().cycle().take(24).enumerate() {
                let at = (i as u64) * 1_000_000_000 / fps;
                while audio_sample * 1_000_000_000 / 48_000 <= at {
                    let ts = audio_sample * 1_000_000_000 / 48_000;
                    audio_tx
                        .begin_frame(MediaFrame::Audio {
                            frame_info: AudioFrameInfo::new(
                                codec,
                                FrameType::CodedFrames,
                                SampleRate::Hz48000,
                                SampleFormat::S16,
                                ChannelLayout::Stereo,
                                ts,
                            ),
                            payload: payload.clone(),
                        })
                        .unwrap();
                    let mut clock = Some(ts);
                    while audio_tx.has_pending() {
                        for packet in take_packets(&mut audio_tx, 16, 8192, clock.take()) {
                            receive(ts, &mut audio_rx, Some(packet));
                        }
                    }
                    assert!(clock.is_none());
                    audio_sample += samples;
                }
                let rank = (i / source.len() * (source.len() + 1)) as u64
                    + u64::from(unit.picture_header().ph_pic_order_cnt_lsb);
                for mut packet in packetize(&mut video_tx, unit, 0) {
                    packet.header.timestamp = u32::try_from(rank * 90_000 / fps).unwrap();
                    receive(at, &mut video_rx, Some(packet));
                }
            }
            let end = 24 * 1_000_000_000 / fps;
            receive(end, &mut video_rx, None);
            receive(end, &mut audio_rx, None);
            join.finish(|_, frame, ()| frames.push(frame));
            assert!(join.poll_timeout().is_none());
            for video in [false, true] {
                assert!(
                    frames
                        .iter()
                        .map(stamp)
                        .filter(|f| f.0 == video)
                        .eq(original.iter().copied().filter(|f| f.0 == video))
                );
            }
            let mut mux = MpegTsMuxer::new(Default::default()).unwrap();
            let mut bytes = BytesMut::new();
            let mut last_dts = 0;
            let mut videos = 0;
            let mut audios = 0;
            for frame in &frames {
                mux.push_frame(frame, &mut bytes).unwrap();
                if !frame.is_sequence_header() {
                    let dts = frame.get_decode_timestamp_ns();
                    assert!(dts >= last_dts, "{fps} {codec:?}: {last_dts} -> {dts}");
                    last_dts = dts;
                    if frame.is_audio() {
                        assert!(
                            videos > 0,
                            "the first audio AU must clear the keyframe gate"
                        );
                        audios += 1;
                    } else {
                        assert!(frame.is_video());
                        videos += 1;
                    }
                }
            }
            assert_eq!(videos, 24);
            assert_eq!(audios * samples, audio_sample);
        }
    }
}
