use bytes::{Bytes, BytesMut};
use codec_common::{
    FrameType, MediaFrameTimestamp,
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};
use codec_vvc::{VvcAccessUnit, VvcAccessUnitAssembler, VvcAnnexB, VvcNaluType};
use media_core::MediaFrame;
use mpegts_adapter::{
    DemuxTraceEvent, DemuxedFrame, MpegTsAdapterError, MpegTsDemuxConfig, MpegTsMuxConfig,
    MpegTsMuxPlan, MpegTsMuxer, MpegTsStreamDemuxEngine, ticks_to_ns_u64,
};
use mpegts_formats::{
    PesHeader, Pid, PmtSection, TS_PACKET_LEN, TsDescriptor, TsPacket, VvcTemporalPlan,
    VvcTemporalRange,
};
use wire_codec::WireDecode;

const B: &[u8] = include_bytes!("../../../codec/vvc/tests/vvenc-b.vvc");
const CRA: &[u8] = include_bytes!("../../../codec/vvc/tests/vvenc-cra.vvc");
const BASE: u16 = 0x0100;
const MID: u16 = 0x02ab;
const TOP: u16 = 0x0123;
const ORIGIN: u64 = (1 << 33) - 2_000;
const TIDS: [u8; 12] = [0, 3, 4, 5, 5, 4, 5, 5, 3, 4, 5, 5];
const POC: [u64; 12] = [7, 3, 1, 0, 2, 5, 4, 6, 11, 9, 8, 10];

fn access_units(bytes: &'static [u8]) -> Vec<VvcAccessUnit> {
    let annex_b = VvcAnnexB::decode_exact(Bytes::from_static(bytes)).unwrap();
    let mut assembler = VvcAccessUnitAssembler::default();
    let mut units = Vec::new();
    for record in annex_b.units() {
        units.extend(assembler.push(record.nal.clone(), ()).unwrap());
    }
    units.extend(assembler.finish().unwrap());
    units
}

fn video(unit: &VvcAccessUnit, pts: u64, dts: u64) -> MediaFrame {
    MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VVC,
            if unit.can_start_stream() {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            },
            MediaFrameTimestamp::new(
                ticks_to_ns_u64(i128::from(pts)).unwrap(),
                ticks_to_ns_u64(i128::from(dts)).unwrap(),
            ),
        ),
        payload: VideoFrameUnit::Vvc {
            unit: Box::new(unit.clone()),
        },
    }
}

fn announce(unit: &VvcAccessUnit) -> MediaFrame {
    MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::from(unit.config().clone())),
        layer_id: None,
    }
}

fn config() -> MpegTsMuxConfig {
    MpegTsMuxConfig {
        pat_pmt_interval_ns: u64::MAX,
        pcr_interval_ns: 0,
        base_timestamp_ticks: ORIGIN,
        ..Default::default()
    }
}

fn plan(ranges: &[(u16, u8, u8)]) -> VvcTemporalPlan {
    VvcTemporalPlan::try_new(
        Pid::new(BASE).unwrap(),
        ranges.iter().map(|&(pid, min, max)| {
            (
                Pid::new(pid).unwrap(),
                VvcTemporalRange::try_new(min, max).unwrap(),
            )
        }),
    )
    .unwrap()
}

fn muxer() -> MpegTsMuxer {
    MpegTsMuxer::new_with_vvc_temporal_plan(
        config(),
        plan(&[(TOP, 5, 5), (BASE, 0, 3), (MID, 4, 4)]),
    )
    .unwrap()
}

fn packets(raw: &[u8]) -> impl Iterator<Item = TsPacket> + '_ {
    let (packets, trailing) = raw.as_chunks::<TS_PACKET_LEN>();
    assert!(trailing.is_empty());
    packets
        .iter()
        .map(|data| TsPacket::decode_exact(data.as_slice()).unwrap())
}

fn pmt(raw: &[u8]) -> PmtSection {
    let packet = packets(raw)
        .find(|packet| packet.pid == config().pmt_pid)
        .unwrap();
    assert_eq!(packet.payload[0], 0);
    PmtSection::decode_exact(&packet.payload[1..]).unwrap()
}

// VVenC's POC and TID sequences include missing temporal IDs, B pictures,
// equal PTS/DTS, and negative composition offsets across a 33-bit wrap.
// This fixture has no AUD. After the synthesized AUD, the leading zero
// byte in front of a non-parameter VCL start code is no longer needed.
#[test]
fn vvenc_b_wire_bytes_and_decode_order_across_three_pids() {
    let units = access_units(B);
    assert_eq!(
        units
            .iter()
            .map(VvcAccessUnit::temporal_id)
            .collect::<Vec<_>>(),
        TIDS
    );
    let mut mux = muxer();
    let mut out = BytesMut::new();
    mux.push_frame(&announce(&units[0]), &mut out).unwrap();
    assert!(out.is_empty());

    let offsets = [
        0, 613, 775, 907, 1047, 1138, 1254, 1357, 1421, 1583, 1683, 1799, 1901,
    ];
    let routes = [
        BASE, BASE, MID, TOP, TOP, MID, TOP, TOP, BASE, MID, TOP, TOP,
    ];
    let mut counters = [0_u8; 3];
    for (i, unit) in units.iter().enumerate() {
        let start = out.len();
        let pts = POC[i] * 3_000;
        let dts = i as u64 * 3_000;
        mux.push_frame(&video(unit, pts, dts), &mut out).unwrap();
        let mut pes = Vec::new();
        let mut clocks = Vec::new();
        let stream = [BASE, MID, TOP]
            .iter()
            .position(|&pid| pid == routes[i])
            .unwrap();
        for pkt in packets(&out[start..]) {
            if pkt.pid.get() == 0 || pkt.pid == config().pmt_pid {
                assert_eq!(i, 0);
                continue;
            }
            let af = pkt.adaptation_field.as_ref();
            if let Some(clock) = af.and_then(|af| af.pcr) {
                assert_eq!(pkt.pid.get(), BASE);
                assert!(pes.is_empty());
                clocks.push(clock.ticks_27mhz());
            }
            if pkt.payload.is_empty() {
                assert_ne!(stream, 0);
                assert!(!pkt.payload_unit_start_indicator);
                assert!(af.is_some_and(|af| af.pcr.is_some() && !af.random_access_indicator));
                assert_eq!(pkt.continuity_counter, counters[0].wrapping_sub(1) & 15);
                continue;
            }
            assert_eq!(pkt.pid.get(), routes[i]);
            assert_eq!(pkt.payload_unit_start_indicator, pes.is_empty());
            assert_eq!(
                af.is_some_and(|af| af.random_access_indicator),
                i == 0 && pes.is_empty()
            );
            assert_eq!(pkt.continuity_counter, counters[stream]);
            counters[stream] = (counters[stream] + 1) & 15;
            pes.extend_from_slice(&pkt.payload);
        }
        // PCR preserves the original nanosecond instant at 27 MHz.
        let raw_ns = ticks_to_ns_u64(i128::from(dts)).unwrap();
        assert_eq!(
            clocks,
            [(ORIGIN * 300 + raw_ns * 27 / 1000) % ((1 << 33) * 300)]
        );
        let (header, body) = PesHeader::decode_prefix(pes.as_slice()).unwrap();
        assert_eq!(header.stream_id, 0xe0 + stream as u8);
        assert_eq!(usize::from(header.pes_packet_length), pes.len() - 6);
        assert_eq!(header.pts.unwrap().get(), (ORIGIN + pts) % (1 << 33));
        assert_eq!(
            header.dts.map(|t| t.get()),
            (pts != dts).then_some((ORIGIN + dts) % (1 << 33))
        );
        let aud = [
            0,
            0,
            0,
            1,
            0,
            0xa1 + TIDS[i],
            if i == 0 { 0x88 } else { 0x28 },
        ];
        assert_eq!(&body[..aud.len()], &aud);
        assert_eq!(
            &body[aud.len()..],
            &B[offsets[i] + usize::from(i != 0)..offsets[i + 1]]
        );
    }
    // Table 2-49 + Table 2-133, independently laid out from the SPS
    // (Main 10, main tier, frame-only, level 1) and the planned ranges.
    let declaration = packets(&out).find(|p| p.pid == config().pmt_pid).unwrap();
    assert_eq!(
        declaration.payload.as_ref(),
        &[
            0, 2, 0xb0, 0x4c, 0, 1, 0xc1, 0, 0, 0xe1, 0, 0xf0, 0, 0x33, 0xe1, 0, 0xf0, 16, 4, 4,
            0xff, 0xc0, 0xc0, 0xc0, 0x39, 8, 2, 0, 0x10, 16, 0xdf, 0xf0, 0xf8, 0xfb, 0x34, 0xe2,
            0xab, 0xf0, 16, 4, 4, 0xb3, 0xc1, 0xc0, 0xc1, 0x39, 8, 2, 0, 0x10, 16, 0xdf, 0xf0,
            0xfc, 0xfc, 0x34, 0xe1, 0x23, 0xf0, 16, 4, 4, 0xb3, 0xc2, 0xc1, 0xc2, 0x39, 8, 2, 0,
            0x10, 16, 0xdf, 0xf0, 0xfd, 0xfd, 0x8f, 0xac, 0x11, 0x55,
        ]
    );
    let frames = demux(&out);
    assert_eq!(frames.len(), units.len() + 1);
    assert!(frames[0].is_synthesized_config);
    let generation = frames[0].vvc_config_generation.unwrap();
    for (i, frame) in frames[1..].iter().enumerate() {
        assert_eq!(frame.pid.get(), BASE);
        assert_eq!(frame.physical_pid.get(), routes[i]);
        assert_eq!(frame.vvc_config_generation, Some(generation));
        assert_eq!(frame.pts_ticks_rel, POC[i] * 3_000);
        assert_eq!(frame.dts_ticks_rel, i as u64 * 3_000);
        let delivered = picture(frame);
        assert_eq!(
            delivered.units()[0].0.header().nal_unit_type,
            VvcNaluType::AudNut
        );
        assert_eq!(&delivered.units()[1..], units[i].units());
        assert_eq!(delivered.config(), units[i].config());
    }
}

fn demux(out: &[u8]) -> Vec<DemuxedFrame> {
    let mut reader = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
        strict_eof: true,
        ..Default::default()
    });
    let mut frames = Vec::new();
    let mut collect = |event: DemuxTraceEvent<'_>| {
        if let DemuxTraceEvent::Frame(frame) = event {
            frames.push(*frame);
        }
    };
    for chunk in out.chunks(17) {
        reader.push_bytes_traced(chunk, &mut collect).unwrap();
    }
    reader.finish_eof_traced(&mut collect).unwrap();
    assert_eq!(
        reader.stream_info().unwrap().video_pid,
        Some(config().video_pid)
    );
    assert_eq!(reader.cc_discontinuities(), 0);
    assert_eq!(reader.total_buffered_bytes(), 0);
    assert_eq!(reader.pending_vvc_packet_seqs().count(), 0);
    frames
}

fn picture(frame: &DemuxedFrame) -> &VvcAccessUnit {
    let MediaFrame::Video {
        payload: VideoFrameUnit::Vvc { unit },
        ..
    } = &frame.frame
    else {
        panic!("expected a VVC picture")
    };
    unit
}

#[test]
fn cra_and_prefix_aps_survive_continuity_wrap_and_uneven_ranges() {
    let units = access_units(CRA);
    assert_eq!(units.len(), 37);
    let mut mux = MpegTsMuxer::new_with_vvc_temporal_plan(
        config(),
        plan(&[(BASE, 0, 0), (MID, 1, 3), (TOP, 4, 4)]),
    )
    .unwrap();
    let mut out = BytesMut::new();
    for (i, au) in units.iter().enumerate() {
        let t = i as u64 * 3_000;
        mux.push_frame(&video(au, t, t), &mut out).unwrap();
    }
    let mut next = [0u8; 3];
    let mut wrapped = [false; 3];
    for p in packets(&out).filter(|p| !p.payload.is_empty()) {
        let Some(index) = [BASE, MID, TOP].iter().position(|&pid| pid == p.pid.get()) else {
            continue;
        };
        assert_eq!(p.continuity_counter, next[index]);
        next[index] = (next[index] + 1) & 15;
        wrapped[index] |= next[index] == 0;
    }
    assert!(wrapped[1] && wrapped[2]);
    let frames = demux(&out);
    let delivered = frames
        .iter()
        .filter(|f| !f.is_synthesized_config)
        .collect::<Vec<_>>();
    assert_eq!(delivered.len(), units.len());
    for (unit, frame) in units.iter().zip(delivered) {
        let expected_pid = match unit.temporal_id() {
            0 => BASE,
            1..=3 => MID,
            4 => TOP,
            _ => unreachable!(),
        };
        assert_eq!(frame.physical_pid.get(), expected_pid);
        assert_eq!(&picture(frame).units()[1..], unit.units());
        assert_eq!(picture(frame).config(), unit.config());
    }
}

// The source VPS describes two spatial layers. Select OLS 0 once in the
// codec, then split its five complete pictures by TID, never by layer_id.
fn vtm_ols0() -> Vec<VvcAccessUnit> {
    use codec_vvc::access::{VvcAccessUnitSplitter, VvcLayerSurvey, VvcOperatingPoint};

    let source = VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!(
        "../../../codec/vvc/tests/vtm-spatial.vvc"
    )))
    .unwrap();
    let mut survey = VvcLayerSurvey::default();
    let mut splitter = VvcAccessUnitSplitter::default();
    let mut physical = Vec::new();
    for record in source.units() {
        survey.observe(record.nal.header());
        physical.extend(splitter.push(record.nal.clone(), ()).unwrap());
    }
    physical.extend(splitter.finish().unwrap());
    let selected = survey
        .select_ols(
            &physical[0],
            Some(VvcOperatingPoint::try_new(0, 4).unwrap()),
            None,
        )
        .unwrap();
    let mut assembler = VvcAccessUnitAssembler::default();
    let mut pictures = Vec::new();
    for au in physical {
        for (nal, _) in selected.extract_au(au).unwrap() {
            pictures.extend(assembler.push(nal, ()).unwrap());
        }
    }
    pictures.extend(assembler.finish().unwrap());
    pictures
}

#[test]
fn vtm_independent_ols_preserves_existing_aud_opi_vps_and_sei() {
    let units = vtm_ols0();
    assert_eq!(
        units
            .iter()
            .map(VvcAccessUnit::temporal_id)
            .collect::<Vec<_>>(),
        [0, 2, 3, 4, 4]
    );
    let mut mux = MpegTsMuxer::new_with_vvc_temporal_plan(
        config(),
        plan(&[(BASE, 0, 0), (MID, 1, 2), (TOP, 3, 4)]),
    )
    .unwrap();
    let mut out = BytesMut::new();
    for (i, unit) in units.iter().enumerate() {
        assert_eq!(unit.layer_id().get(), 0);
        let t = i as u64 * 3_000;
        mux.push_frame(&video(unit, t, t), &mut out).unwrap();
    }
    let frames = demux(&out);
    assert_eq!(frames.len(), units.len() + 1);
    for ((original, frame), pid) in units
        .iter()
        .zip(&frames[1..])
        .zip([BASE, MID, TOP, TOP, TOP])
    {
        assert_eq!(frame.physical_pid.get(), pid);
        assert_eq!(picture(frame), original);
    }
}

#[test]
fn vvc_mux_plan_checks_pid_conflicts_and_starts_independent_sessions() {
    let cfg = config();
    let layout = plan(&[(BASE, 0, 3), (MID, 4, 4), (TOP, 5, 5)]);
    assert!(matches!(
        MpegTsMuxPlan::try_new(
            MpegTsMuxConfig {
                audio_pid: Pid::new(MID).unwrap(),
                ..cfg
            },
            Some(layout.clone())
        ),
        Err(MpegTsAdapterError::InvalidConfig(_))
    ));
    let checked = MpegTsMuxPlan::try_new(cfg, Some(layout.clone())).unwrap();
    assert_eq!(checked.config(), cfg);
    assert_eq!(checked.vvc_temporal_plan(), Some(&layout));
    let units = access_units(B);
    let first_gop = |mut mux: MpegTsMuxer| {
        let mut out = BytesMut::new();
        mux.push_frame(&announce(&units[0]), &mut out).unwrap();
        for (i, unit) in units.iter().enumerate() {
            mux.push_frame(&video(unit, POC[i] * 3000, i as u64 * 3000), &mut out)
                .unwrap();
        }
        out
    };
    let session = checked.muxer();
    assert!(session.requires_vvc());
    assert!(
        session
            .check_video_assignment(VideoCodecCommon::AVC)
            .is_err()
    );
    let expected = first_gop(muxer());
    assert_eq!(first_gop(session), expected);
    assert_eq!(first_gop(checked.muxer()), expected);
    let plain = MpegTsMuxPlan::default();
    assert!(plain.vvc_temporal_plan().is_none());
    assert_eq!(
        first_gop(plain.muxer()),
        first_gop(MpegTsMuxer::new(MpegTsMuxConfig::default()).unwrap())
    );
}

#[test]
fn a_plan_is_opt_in_and_checked_before_emitting_anything() {
    use codec_common::video::Vp8VideoConfig;

    let cfg = config();
    for conflict in [cfg.pmt_pid, cfg.audio_pid] {
        let result = MpegTsMuxer::new_with_vvc_temporal_plan(
            cfg,
            plan(&[(BASE, 0, 0), (conflict.get(), 1, 5)]),
        );
        assert!(matches!(result, Err(MpegTsAdapterError::InvalidConfig(_))));
    }
    assert!(matches!(
        MpegTsMuxer::new_with_vvc_temporal_plan(
            MpegTsMuxConfig {
                video_pid: Pid::new(MID).unwrap(),
                ..cfg
            },
            plan(&[(BASE, 0, 5)]),
        ),
        Err(MpegTsAdapterError::InvalidConfig(_))
    ));
    let mut mux = muxer();
    let mut out = BytesMut::new();
    let other = MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::Vp8(Vp8VideoConfig::default())),
        layer_id: None,
    };
    assert!(matches!(
        mux.push_frame(&other, &mut out),
        Err(MpegTsAdapterError::UnsupportedVideoCodec(_))
    ));
    let cra = &access_units(CRA)[0];
    for invalid in [announce(cra), video(cra, 0, 0)] {
        assert!(matches!(
            mux.push_frame(&invalid, &mut out),
            Err(MpegTsAdapterError::UnsupportedVvc { pid: BASE, .. })
        ));
        assert!(out.is_empty());
    }
    let units = access_units(B);
    mux.push_frame(&announce(&units[0]), &mut out).unwrap();
    assert!(matches!(
        mux.push_frame(&video(&units[2], 0, 0), &mut out),
        Err(MpegTsAdapterError::UnsupportedVvc { pid: MID, .. })
    ));
    assert!(out.is_empty());

    let key = video(&units[0], 0, 0);
    let mut default_out = BytesMut::new();
    MpegTsMuxer::new(cfg)
        .unwrap()
        .push_frame(&key, &mut default_out)
        .unwrap();
    let plain = pmt(&default_out);
    assert_eq!(plain.streams.len(), 1);
    assert_eq!(plain.streams[0].stream_type, 0x33);
    assert!(plain.streams[0].descriptors.is_empty());
    let mut one = MpegTsMuxer::new_with_vvc_temporal_plan(cfg, plan(&[(BASE, 0, 5)])).unwrap();
    one.push_frame(&key, &mut out).unwrap();
    let described = pmt(&out);
    assert_eq!(described.streams.len(), 1);
    assert!(
        matches!(&described.streams[0].descriptors[..], [TsDescriptor::VvcVideo(d)]
        if d.temporal_range == Some(VvcTemporalRange::try_new(0, 5).unwrap()))
    );
    assert_eq!(&out[2 * TS_PACKET_LEN..], &default_out[2 * TS_PACKET_LEN..]);
}

#[test]
fn invalid_dts_pts_or_uncovered_tid_roll_back_the_output_and_every_pid() {
    let units = access_units(B);
    let build = || {
        MpegTsMuxer::new_with_vvc_temporal_plan(config(), plan(&[(BASE, 0, 3), (MID, 4, 4)]))
            .unwrap()
    };
    let run = |inject| {
        let mut mux = build();
        let mut out = BytesMut::from(&b"prefix"[..]);
        mux.push_frame(&video(&units[0], 0, 0), &mut out).unwrap();
        mux.push_frame(&video(&units[1], 3_000, 3_000), &mut out)
            .unwrap();
        if inject {
            let before = out.clone();
            let mut sub_tick = video(&units[2], 3_000, 3_000);
            let MediaFrame::Video { frame_info, .. } = &mut sub_tick else {
                unreachable!()
            };
            frame_info.timestamp.set_dts(frame_info.timestamp.dts() + 1);
            for frame in [
                sub_tick,
                video(&units[2], 6_000, 3_000),
                video(&units[2], 6_000, 2_999),
                video(&units[2], 3_000 + (1 << 32), 3_000 + (1 << 32)),
                video(&units[2], 6_000 + (1 << 32), 6_000),
                video(&units[2], 6_000 + (1 << 33), 6_000),
                video(&units[3], 6_000, 6_000),
            ] {
                assert!(matches!(
                    mux.push_frame(&frame, &mut out),
                    Err(MpegTsAdapterError::UnsupportedVvc { .. })
                ));
                assert_eq!(out, before);
            }
        }
        mux.push_frame(&video(&units[2], 6_000, 6_000), &mut out)
            .unwrap();
        mux.mark_segment_boundary();
        if inject {
            let before = out.clone();
            assert!(matches!(
                mux.push_frame(&video(&units[2], 9_000, 9_000), &mut out),
                Err(MpegTsAdapterError::UnsupportedVvc { pid: MID, .. })
            ));
            assert_eq!(out, before);
        }
        mux.push_frame(&video(&units[0], 9_000, 9_000), &mut out)
            .unwrap();
        mux.push_frame(&video(&units[2], 12_000, 12_000), &mut out)
            .unwrap();
        out
    };
    assert_eq!(run(true), run(false));
}

#[test]
fn a_dci_binds_all_descriptors_and_cannot_change_midstream() {
    use codec_vvc::VvcNalUnit;

    let key = &access_units(B)[0];
    let with_dci = |profile, level| {
        let dci =
            VvcNalUnit::decode_exact(&[0, 0x69, 0, profile, level, 0x80, 0, 0x40][..]).unwrap();
        let mut nals = key.clone().into_nals();
        nals.insert(0, dci);
        VvcAccessUnit::try_new(None, nals).unwrap()
    };
    let mut mux = muxer();
    let mut out = BytesMut::new();
    mux.push_frame(&announce(key), &mut out).unwrap();
    for incompatible in [with_dci(4, 0x23), with_dci(2, 0x0f)] {
        assert!(matches!(
            mux.push_frame(&video(&incompatible, 0, 0), &mut out),
            Err(MpegTsAdapterError::UnsupportedVvc { pid: BASE, .. })
        ));
        assert!(out.is_empty());
    }
    let declared = with_dci(2, 0x23);
    mux.push_frame(&video(&declared, 0, 0), &mut out).unwrap();
    for stream in pmt(&out).streams {
        assert!(
            matches!(&stream.descriptors[..], [TsDescriptor::Hierarchy(_), TsDescriptor::VvcVideo(d)]
            if d.profile_idc == 1 && d.level_idc == 0x23 && d.frame_only_constraint_flag)
        );
    }
    let before = out.clone();
    assert!(matches!(
        mux.push_frame(&video(&with_dci(2, 0x33), 3_000, 3_000), &mut out),
        Err(MpegTsAdapterError::UnsupportedVvc { pid: BASE, .. })
    ));
    assert_eq!(out, before);
    mux.push_frame(&video(&declared, 3_000, 3_000), &mut out)
        .unwrap();
    assert_eq!(demux(&out).len(), 3);
}

#[test]
fn a_subset_cannot_install_an_unannounced_pps_for_a_later_base_picture() {
    use codec_vvc::{VvcNalUnit, VvcNaluHeader, VvcTemporalIdPlus1};

    let units = access_units(B);
    let high = &units[2];
    let pps = high.config().pps();
    let mut bytes = pps.payload().to_vec();
    bytes[0] |= 4; // pps_pic_parameter_set_id = 1; current picture still uses 0
    let other = VvcNalUnit::try_new(
        VvcNaluHeader {
            nuh_temporal_id_plus1: VvcTemporalIdPlus1::try_from(5).unwrap(),
            ..pps.header()
        },
        bytes.into(),
    )
    .unwrap();
    let mut nals = high.clone().into_nals();
    nals.insert(0, other);
    let hidden = VvcAccessUnit::try_new(Some(high.config().clone()), nals).unwrap();
    assert!(hidden.config().same_base_sets(high.config()));
    let mut mux = muxer();
    let mut out = BytesMut::new();
    mux.push_frame(&video(&units[0], 0, 0), &mut out).unwrap();
    let before = out.clone();
    assert!(matches!(
        mux.push_frame(&video(&hidden, 3_000, 3_000), &mut out),
        Err(MpegTsAdapterError::UnsupportedVvc { pid: MID, .. })
    ));
    assert_eq!(out, before);
    mux.push_frame(&video(high, 3_000, 3_000), &mut out)
        .unwrap();
    assert_eq!(demux(&out).len(), 3);
}

#[test]
fn an_external_temporal_limit_cannot_hide_a_conflicting_in_band_opi() {
    use codec_vvc::{VvcNalUnit, access::VvcOperatingPoint};

    // OLS 0, opi_htid_plus1 = 4. The input explicitly selected TID 5.
    let opi = VvcNalUnit::decode_exact(&[0, 0x61, 0xf1][..]).unwrap();
    let mut assembler = VvcAccessUnitAssembler::default()
        .with_operating_point(VvcOperatingPoint::try_new(0, 5).unwrap());
    let key = &access_units(B)[0];
    for nal in std::iter::once(opi).chain(key.clone().into_nals()) {
        assert!(assembler.push(nal, ()).unwrap().is_none());
    }
    let au = assembler.finish().unwrap().unwrap();
    assert_eq!(au.operating_point().highest_tid(), 5);
    let mut mux = muxer();
    let mut out = BytesMut::new();
    assert!(matches!(
        mux.push_frame(&video(&au, 0, 0), &mut out),
        Err(MpegTsAdapterError::UnsupportedVvc { pid: BASE, .. })
    ));
    assert!(out.is_empty());
    mux.push_frame(&video(key, 0, 0), &mut out).unwrap();
    assert_eq!(demux(&out).len(), 2);
}

#[test]
fn audio_only_pmt_change_defers_repetition_until_a_temporal_zero_picture() {
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
    use codec_common::audio::AudioConfig;

    let units = access_units(CRA);
    let mut mux =
        MpegTsMuxer::new_with_vvc_temporal_plan(config(), plan(&[(BASE, 0, 0), (TOP, 1, 4)]))
            .unwrap();
    let mut out = BytesMut::new();
    mux.push_frame(&video(&units[0], 0, 0), &mut out).unwrap();
    let first = pmt(&out);
    let offset = out.len();
    let asc = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap();
    mux.push_frame(
        &MediaFrame::audio_config(0, AudioConfig::AAC(Box::new(asc))).unwrap(),
        &mut out,
    )
    .unwrap();
    assert_eq!(out.len(), offset);
    for (i, unit) in units[1..16].iter().enumerate() {
        let t = (i as u64 + 1) * 3_000;
        mux.push_frame(&video(unit, t, t), &mut out).unwrap();
    }
    let second = pmt(&out[offset..]);
    assert_eq!(second.version_number, first.version_number + 1);
    assert_eq!(&second.streams[..2], &first.streams);
    assert_eq!(second.streams[2].elementary_pid, config().audio_pid);
    assert_eq!(second.pcr_pid, config().video_pid);
    let cra = &units[16];
    let bare = VvcAccessUnit::try_new(
        Some(units[15].config().clone()),
        cra.clone()
            .into_nals()
            .into_iter()
            .filter(|nal| {
                !matches!(
                    nal.header().nal_unit_type,
                    VvcNaluType::SpsNut | VvcNaluType::PpsNut
                )
            })
            .collect(),
    )
    .unwrap();
    assert!(!bare.can_start_stream());
    mux.push_frame(&video(&bare, 48_000, 48_000), &mut out)
        .unwrap();
    let frames = demux(&out);
    let video = frames
        .iter()
        .filter(|df| !df.is_synthesized_config)
        .collect::<Vec<_>>();
    assert_eq!(video.len(), 17);
    assert_eq!(
        video[0].vvc_config_generation,
        video[1].vvc_config_generation
    );
    for (frame, expected) in video.iter().zip(&units[..17]) {
        assert_eq!(&picture(frame).units()[1..], expected.units());
    }
}

#[test]
fn whole_pmt_budget_is_checked_on_the_configuration_that_overflows_it() {
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
    use codec_common::audio::AudioConfig;
    use codec_vvc::VvcNalUnit;
    use mpegts_formats::MpegTsFormatError;

    // In this SPS the PTL starts at payload byte 2. Signal level 2.1
    // overall and level 1 at TID 4 (inherited by absent lower entries).
    let sample = &access_units(B)[0];
    let with_profiles = |count: u8| {
        let mut nals = sample.clone().into_nals();
        let original = nals[0].payload();
        assert_eq!(&original[..7], &[0, 0xab, 2, 16, 0x80, 0, 0]);
        let mut bytes = vec![0, 0xab, 2, 0x23, 0x80, 0x80, 16, count];
        for id in 0..count {
            bytes.extend_from_slice(&[b'A', b'B', b'C', id + 1]);
        }
        bytes.extend_from_slice(&original[7..]);
        nals[0] = VvcNalUnit::try_new(nals[0].header(), bytes.into()).unwrap();
        VvcAccessUnit::try_new(None, nals).unwrap()
    };
    let mut mux = MpegTsMuxer::new_with_vvc_temporal_plan(
        config(),
        plan(&[
            (BASE, 0, 1),
            (0x110, 2, 2),
            (0x111, 3, 3),
            (MID, 4, 4),
            (TOP, 5, 5),
        ]),
    )
    .unwrap();
    let mut out = BytesMut::new();
    let too_big = with_profiles(46);
    assert!(matches!(
        mux.push_frame(&announce(&too_big), &mut out),
        Err(MpegTsAdapterError::Format(
            MpegTsFormatError::SectionLengthOutOfBounds { .. }
        ))
    ));
    // Five 201-byte ES entries + 13 bytes = 1018. Adding one AAC entry
    // would exceed the maximum PMT section_length of 1021 by two bytes.
    let fits = with_profiles(45);
    mux.push_frame(&announce(&fits), &mut out).unwrap();
    let asc = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap();
    let audio = MediaFrame::audio_config(0, AudioConfig::AAC(Box::new(asc))).unwrap();
    assert!(matches!(
        mux.push_frame(&audio, &mut out),
        Err(MpegTsAdapterError::Format(
            MpegTsFormatError::SectionLengthOutOfBounds { .. }
        ))
    ));
    assert!(out.is_empty());
    mux.push_frame(&video(&fits, 0, 0), &mut out).unwrap();
    let mut section = Vec::new();
    for (i, packet) in packets(&out)
        .filter(|p| p.pid == config().pmt_pid)
        .enumerate()
    {
        assert_eq!(packet.payload_unit_start_indicator, i == 0);
        assert_eq!(packet.continuity_counter, i as u8);
        section.extend_from_slice(&packet.payload);
    }
    assert_eq!(section.len(), 1 + 3 + 1018);
    let pmt = PmtSection::decode_exact(&section[1..]).unwrap();
    assert_eq!(pmt.streams.len(), 5);
    for (stream, level) in pmt.streams.iter().zip([16, 16, 16, 16, 0x23]) {
        assert!(matches!(&stream.descriptors[1], TsDescriptor::VvcVideo(d)
            if d.level_idc == level && d.sub_profile_idc.len() == 45));
    }
    assert_eq!(demux(&out).len(), 2);
}
