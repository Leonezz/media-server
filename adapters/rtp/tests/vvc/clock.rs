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
    let spec =
        RtpTrackSpec::negotiated(RtpVideoCodec::H266, 117, 90_000, None, Some(fmtp)).unwrap();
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
