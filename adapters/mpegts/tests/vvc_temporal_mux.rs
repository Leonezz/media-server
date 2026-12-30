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
use wire_codec::{WireDecode, WireEncode};

const B: &[u8] = include_bytes!("../../../codec/vvc/tests/vvenc-b.vvc");
const CRA: &[u8] = include_bytes!("../../../codec/vvc/tests/vvenc-cra.vvc");
const ALL_INTRA: &[u8] = include_bytes!("../../../codec/vvc/tests/vvenc-all-intra.vvc");
const HDR: &[u8] = include_bytes!("../../../codec/vvc/tests/vvenc-hdr.vvc");
const VTM: &[u8] = include_bytes!("../../../analyzer/inputs/tests/vtm.vvc");
// Main 10, main tier. VVenC signals level 1 and VTM signals level 3.1.
const VVENC_RATE: i128 = 128 * 1_100;
const VTM_RATE: i128 = 10_000 * 1_100;
const BASE: u16 = 0x0100;
const MID: u16 = 0x02ab;
const TOP: u16 = 0x0123;
const ORIGIN: u64 = (1 << 33) - 2_000;
const TIDS: [u8; 12] = [0, 3, 4, 5, 5, 4, 5, 5, 3, 4, 5, 5];
const POC: [u64; 12] = [7, 3, 1, 0, 2, 5, 4, 6, 11, 9, 8, 10];

fn access_units(bytes: impl Into<Bytes>) -> Vec<VvcAccessUnit> {
    let annex_b = VvcAnnexB::decode_exact(bytes.into()).unwrap();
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

// Independent of both the TS parser and the muxer's interval calculations.
// Read PCR_base from the byte containing its final bit (§2.4.2.3) and
// model the 512-byte queues one byte at a time, including TS overhead.
fn check_clock(raw: &[u8], rate: i128, max_interval: i128) -> usize {
    const SECOND: i128 = 27_000_000;
    const WRAP: i128 = (1 << 33) * 300;
    let pid = |p: &[u8]| u16::from_be_bytes([p[1] & 31, p[2]]);
    let mut clocks = Vec::<(usize, i128)>::new();
    let mut video_clock = false;
    let audio_pid = config().audio_pid.get();
    let (packets, tail) = raw.as_chunks::<188>();
    assert!(tail.is_empty());
    for (n, p) in packets.iter().enumerate() {
        assert_eq!(p[0], 0x47);
        if p[3] & 0x20 != 0 && p[4] >= 7 && p[5] & 0x10 != 0 {
            if pid(p) == BASE {
                video_clock = true;
            } else {
                assert!(!video_clock);
                assert_eq!(pid(p), audio_pid);
            }
            let bits = u64::from_be_bytes([0, 0, p[6], p[7], p[8], p[9], p[10], p[11]]);
            let ext = bits & 511;
            assert!(ext < 300);
            let mut ticks = i128::from((bits >> 15) * 300 + ext);
            if let Some(&(_, previous)) = clocks.last() {
                let elapsed = (ticks - previous).rem_euclid(WRAP);
                assert!((1..=max_interval).contains(&elapsed));
                ticks = previous + elapsed;
            }
            clocks.push((n * 188 + 10, ticks));
        }
    }
    assert!(clocks.len() >= 2);
    let mut interval = 0;
    assert!(video_clock);
    let mut free = [i128::MIN; 4];
    let mut deadlines = [0; 4];
    let mut counters = [None; 4];
    let mut pictures = 0;
    for (n, p) in packets.iter().enumerate() {
        let Some(index) = [BASE, MID, TOP, audio_pid]
            .iter()
            .position(|&id| id == pid(p))
        else {
            continue;
        };
        let audio = pid(p) == audio_pid;
        let rate = if audio { 2_000_000 } else { rate };
        let payload = if p[3] & 0x10 == 0 {
            188
        } else if p[3] & 0x20 != 0 {
            5 + usize::from(p[4])
        } else {
            4
        };
        if let Some(previous) = counters[index].replace(p[3] & 15) {
            assert_eq!(p[3] & 15, (previous + u8::from(payload < 188)) & 15);
        }
        if p[1] & 0x40 != 0 {
            let pes = &p[payload..];
            assert_eq!(&pes[..3], &[0, 0, 1]);
            assert_ne!(pes[7] & 0x80, 0);
            let ts = if pes[7] & 0x40 == 0 {
                &pes[9..]
            } else {
                &pes[14..]
            };
            let tick = (i128::from(ts[0] >> 1 & 7) << 30)
                | (i128::from(u16::from_be_bytes([ts[1], ts[2]]) >> 1) << 15)
                | i128::from(u16::from_be_bytes([ts[3], ts[4]]) >> 1);
            deadlines[index] = clocks[0].1 + (tick * 300 - clocks[0].1).rem_euclid(WRAP);
            pictures += usize::from(!audio);
        }
        for byte in 0..188 {
            let position = n * 188 + byte;
            while interval + 2 < clocks.len() && clocks[interval + 1].0 < position {
                interval += 1;
            }
            let (a, start) = clocks[interval];
            let (b, end) = clocks[interval + 1];
            // Equations (2-4) and (2-5), scaled by rate. A final PCR
            // can share a video payload packet. At EOF extrapolate the
            // rest of it and any trailing audio with the measured slope.
            let arrival = start * rate
                + (position as i128 - a as i128) * (end - start) * rate / (b - a) as i128;
            free[index] = free[index].max(arrival) + 8 * SECOND;
            assert!(
                free[index] - arrival <= 512 * 8 * SECOND,
                "TB at {position}"
            );
            if byte >= payload {
                let deadline = deadlines[index];
                assert!(position >= a);
                assert!(position <= b || audio || n == b / 188);
                let max_delay = if audio { SECOND } else { 10 * SECOND };
                assert!(deadline * rate - arrival <= max_delay * rate);
                // Only video has the additional MB leak stage.
                assert!(
                    free[index] + if audio { 0 } else { 8 * SECOND } <= deadline * rate,
                    "late byte {position} on PID {:#x}",
                    pid(p)
                );
            }
        }
    }
    pictures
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
                clocks.push(clock.ticks_27mhz());
            }
            if pkt.payload.is_empty() {
                assert_eq!(pkt.pid.get(), BASE);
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
        // Main 10, level 1, no explicit NAL HRD. At 128 × 1100 bit/s
        // reserve a full 512-byte TB drain and one further MB byte.
        let lead = (513_u64 * 8 * 27_000_000).div_ceil(128 * 1100);
        assert_eq!(clocks.len(), if i == 0 { 2 } else { 1 });
        assert_eq!(
            clocks.last().copied().unwrap(),
            ((ORIGIN + dts) * 300 - lead) % ((1 << 33) * 300)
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
    assert_eq!(check_clock(&out, VVENC_RATE, 2_700_000), units.len());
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
fn plain_vvc_delivers_each_pes_before_dts_or_its_implied_pts() {
    for (source, rate, reorder) in [
        (B, VVENC_RATE, true),
        (CRA, VVENC_RATE, false),
        (VTM, VTM_RATE, false),
    ] {
        let units = access_units(source);
        let times = |i: usize| {
            let dts = i as u64 * 3000;
            let pts = if reorder { (POC[i] + 8) * 3000 } else { dts };
            (pts, dts)
        };
        for origin in [0, ORIGIN, 126_000] {
            let cfg = MpegTsMuxConfig {
                base_timestamp_ticks: origin,
                ..Default::default()
            };
            let mut mux = MpegTsMuxer::new(cfg).unwrap();
            let mut out = BytesMut::new();
            if origin == ORIGIN {
                mux.push_frame(&announce(&units[0]), &mut out).unwrap();
                assert!(out.is_empty());
            }
            for (i, unit) in units.iter().enumerate() {
                let (pts, dts) = times(i);
                mux.push_frame(&video(unit, pts, dts), &mut out).unwrap();
            }
            assert!(!mux.requires_vvc());
            mux.check_video_assignment(VideoCodecCommon::AVC).unwrap();
            assert_eq!(check_clock(&out, rate, 1_080_000), units.len());
            let frames = demux(&out);
            let pictures = frames
                .iter()
                .filter(|f| matches!(f.frame, MediaFrame::Video { .. }));
            assert_eq!(pictures.clone().count(), units.len());
            for (i, frame) in pictures.enumerate() {
                let (pts, dts) = times(i);
                let h = &frame.vvc_source.as_ref().unwrap().pes[0].header;
                assert_eq!(h.pts.unwrap().get(), (origin + pts) % (1 << 33));
                assert_eq!(
                    h.dts.map(|d| d.get()),
                    (pts != dts).then_some((origin + dts) % (1 << 33))
                );
                assert_eq!(frame.physical_pid, cfg.video_pid);
                assert!(picture(frame).units().ends_with(units[i].units()));
            }
        }
    }
}

#[test]
fn a_single_intermediate_pcr_shares_the_base_pes_even_at_a_segment_boundary() {
    for (source, highest) in [(B, 5), (CRA, 4)] {
        let units = access_units(source);
        for layout in [None, Some(plan(&[(BASE, 0, highest)]))] {
            let cfg = MpegTsMuxConfig {
                pcr_interval_ns: 24_000_000,
                ..config()
            };
            let mut mux = MpegTsMuxPlan::try_new(cfg, layout).unwrap().muxer();
            let mut out = BytesMut::new();
            for i in 0..=units.len() {
                if i == units.len() {
                    mux.mark_segment_boundary();
                }
                let start = out.len();
                let t = i as u64 * 3000;
                mux.push_frame(&video(&units[i % units.len()], t, t), &mut out)
                    .unwrap();
                if i != 0 {
                    let mut clocks = packets(&out[start..])
                        .filter(|p| p.adaptation_field.as_ref().is_some_and(|a| a.pcr.is_some()));
                    assert!(clocks.next().unwrap().payload_unit_start_indicator);
                    let closing = clocks.next().unwrap();
                    assert!(!closing.payload_unit_start_indicator);
                    let data_packets = packets(&out[start..])
                        .filter(|p| p.pid.get() == BASE && !p.payload.is_empty())
                        .count();
                    if data_packets == 1 {
                        assert!(closing.payload.is_empty());
                    } else if !closing.payload.is_empty() {
                        assert_eq!(
                            packets(&out[start..]).last().unwrap().payload,
                            closing.payload
                        );
                    }
                    assert!(clocks.next().is_none());
                }
            }
            assert_eq!(check_clock(&out, VVENC_RATE, 648_000), units.len() + 1);
        }
    }
}

#[test]
fn plain_vvc_uses_the_selected_sublayer_after_an_sps_announcement() {
    use codec_vvc::VvcNalUnit;

    let mut nals = access_units(B).remove(0).into_nals();
    let mut sps = nals[0].payload().to_vec();
    assert_eq!(&sps[3..7], &[16, 0x80, 0, 0]);
    // PTL: level 2 for the full stream, explicit level 1 at TID 3.
    sps[3] = 32;
    sps[5] = 0x40;
    sps.insert(6, 16);
    nals[0] = VvcNalUnit::try_new(nals[0].header(), sps.into()).unwrap();
    let full = VvcAccessUnit::try_new(None, nals.clone()).unwrap();
    // In-band OPI selects OLS 0, opi_htid_plus1 = 4.
    nals.insert(0, VvcNalUnit::decode_exact(&[0, 0x61, 0xf1][..]).unwrap());
    let lower = VvcAccessUnit::try_new(None, nals).unwrap();
    for (unit, tid, rate) in [(&full, 5, 1_500 * 1_100), (&lower, 3, VVENC_RATE)] {
        let mut mux = MpegTsMuxer::new(config()).unwrap();
        let mut out = BytesMut::new();
        mux.push_frame(&announce(&full), &mut out).unwrap();
        mux.push_frame(&video(unit, 0, 0), &mut out).unwrap();
        assert_eq!(check_clock(&out, rate, 2_700_000), 1);
        let closing = packets(&out)
            .last()
            .unwrap()
            .adaptation_field
            .unwrap()
            .pcr
            .unwrap();
        assert_eq!(
            closing.ticks_27mhz(),
            ORIGIN * 300 - (513_u64 * 8 * 27_000_000).div_ceil(rate as u64)
        );
        assert_eq!(
            picture(&demux(&out)[1]).operating_point().highest_tid(),
            tid
        );
    }
}

#[test]
fn plain_vvc_switches_leak_rate_only_with_a_matching_sps() {
    use codec_vvc::VvcNalUnit;

    let unit = &access_units(VTM)[0];
    let mut nals = unit.clone().into_nals();
    let mut sps = nals[1].payload().to_vec();
    assert_eq!(sps[3], 51); // Same SPS ID, level 3.1 -> 4.
    sps[3] = 64;
    nals[1] = VvcNalUnit::try_new(nals[1].header(), sps.into()).unwrap();
    let level4 = VvcAccessUnit::try_new(None, nals).unwrap();
    let mut mux = MpegTsMuxer::new(config()).unwrap();
    let mut out = BytesMut::new();
    for (ticks, picture, rate) in [
        (0, unit, VTM_RATE),
        (3000, &level4, 12_000 * 1_100),
        (6000, unit, VTM_RATE),
    ] {
        let before = out.len();
        let frame = video(picture, ticks, ticks);
        if ticks != 0 {
            assert!(matches!(
                mux.push_frame(&frame, &mut out),
                Err(MpegTsAdapterError::UnsupportedVvc { pid: BASE, .. })
            ));
        }
        mux.push_frame(&announce(picture), &mut out).unwrap();
        assert_eq!(out.len(), before);
        mux.push_frame(&frame, &mut out).unwrap();
        let segment = &out[before..];
        assert_eq!(check_clock(segment, rate, 2_700_000), 1);
        let last = packets(segment)
            .last()
            .unwrap()
            .adaptation_field
            .unwrap()
            .pcr
            .unwrap();
        // A newly arriving audio track can still need a full TB drain.
        let lead = (513_u64 * 8 * 27_000_000)
            .div_ceil(rate as u64)
            .max(512 * 8 * 27_000_000 / 2_000_000 + 1);
        assert_eq!(
            last.ticks_27mhz(),
            ((ORIGIN + ticks) * 300 - lead) % ((1 << 33) * 300)
        );
    }
    let frames = demux(&out);
    assert_eq!(frames.len(), 6);
    for (pair, unit) in frames.as_chunks::<2>().0.iter().zip([unit, &level4, unit]) {
        assert!(pair[0].is_synthesized_config);
        assert_eq!(picture(&pair[1]), unit);
    }
}

#[test]
fn plain_vvc_segments_stand_alone_and_recover_after_a_missing_idr_packet() {
    let units = access_units(VTM);
    let mut mux = MpegTsMuxer::new(MpegTsMuxConfig {
        base_timestamp_ticks: ORIGIN - 9000,
        ..Default::default()
    })
    .unwrap();
    let [first, second] = [0, 9000].map(|base| {
        if base != 0 {
            mux.mark_segment_boundary();
        }
        let mut segment = BytesMut::new();
        for (i, unit) in units.iter().enumerate() {
            let t = base + i as u64 * 3000;
            mux.push_frame(&video(unit, t, t), &mut segment).unwrap();
        }
        assert_eq!(check_clock(&segment, VTM_RATE, 1_080_000), 3);
        let frames = demux(&segment);
        assert_eq!(frames.len(), 4);
        for (frame, original) in frames[1..].iter().zip(&units) {
            assert_eq!(picture(frame), original);
        }
        segment
    });
    let full = [&first[..], &second[..]].concat();
    assert_eq!(check_clock(&full, VTM_RATE, 1_080_000), 6);
    let lost = packets(&first)
        .position(|p| {
            p.pid.get() == BASE && !p.payload_unit_start_indicator && !p.payload.is_empty()
        })
        .unwrap()
        * TS_PACKET_LEN;
    for drop_packet in [false, true] {
        let mut reader = MpegTsStreamDemuxEngine::new(Default::default());
        let mut frames = Vec::new();
        let mut collect = |event: DemuxTraceEvent<'_>| {
            if let DemuxTraceEvent::Frame(frame) = event {
                frames.push(*frame);
            }
        };
        reader
            .push_bytes_traced(&first[..lost], &mut collect)
            .unwrap();
        let resume = lost + usize::from(drop_packet) * TS_PACKET_LEN;
        reader
            .push_bytes_traced(&first[resume..], &mut collect)
            .unwrap();
        reader.finish_segment_traced(&mut collect).unwrap();
        reader.push_bytes_traced(&second, &mut collect).unwrap();
        reader.finish_eof_traced(&mut collect).unwrap();
        assert_eq!(reader.cc_discontinuities(), u64::from(drop_packet));
        assert_eq!(reader.total_buffered_bytes(), 0);
        let pictures = frames
            .iter()
            .filter(|f| matches!(f.frame, MediaFrame::Video { .. }))
            .collect::<Vec<_>>();
        assert_eq!(pictures.len(), if drop_packet { 3 } else { 6 });
        let recovered = &pictures[pictures.len() - 3..];
        assert_eq!(recovered[0].after_discontinuity, drop_packet);
        for (i, frame) in recovered.iter().enumerate() {
            assert_eq!(picture(frame), &units[i]);
            let pes = &frame.vvc_source.as_ref().unwrap().pes[0].header;
            assert_eq!(
                pes.pts.unwrap().get(),
                (ORIGIN + i as u64 * 3000) % (1 << 33)
            );
            assert!(pes.dts.is_none());
        }
    }
}

fn audio_config() -> MediaFrame {
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
    use codec_common::audio::AudioConfig;
    let asc = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap();
    MediaFrame::audio_config(0, AudioConfig::AAC(Box::new(asc))).unwrap()
}

fn aac(ticks: u64) -> MediaFrame {
    use codec_common::audio::{
        AudioCodecCommon, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate,
    };
    MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::AAC,
            FrameType::KeyFrame,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            ticks_to_ns_u64(i128::from(ticks)).unwrap(),
        ),
        // One stereo silent AAC-LC raw_data_block from FFmpeg.
        payload: Bytes::from_static(&[0x21, 0x10, 0, 0, 0, 0x1c]),
    }
}

#[test]
fn the_selected_clock_releases_the_last_vvc_picture_during_an_audio_tail() {
    // VVenC 24 fps across the wrap, then enough 48 kHz AAC to exceed
    // a 128-frame interleave queue. No further video AUD or EOB follows.
    let units = access_units(B);
    let layout = plan(&[(TOP, 5, 5), (BASE, 0, 3), (MID, 4, 4)]);
    for (temporal, interval) in [
        (Some(layout.clone()), 40_000_000),
        (Some(layout), 0),
        (None, 40_000_000),
        (None, 0),
    ] {
        let layered = temporal.is_some();
        let config = MpegTsMuxConfig {
            base_timestamp_ticks: ORIGIN,
            pcr_interval_ns: interval,
            ..Default::default()
        };
        let mut mux = MpegTsMuxPlan::try_new(config, temporal).unwrap().muxer();
        let mut out = BytesMut::new();
        mux.push_frame(&announce(&units[0]), &mut out).unwrap();
        mux.push_frame(&audio_config(), &mut out).unwrap();
        let mut audio = 0;
        for (i, unit) in units.iter().enumerate() {
            let dts = i as u64 * 3750;
            while audio * 1920 < dts {
                mux.push_frame(&aac(audio * 1920), &mut out).unwrap();
                audio += 1;
            }
            mux.push_frame(&video(unit, (POC[i] + 8) * 3750, dts), &mut out)
                .unwrap();
        }
        let tail = out.len() / TS_PACKET_LEN;
        for i in audio..149 {
            mux.push_frame(&aac(i * 1920), &mut out).unwrap();
        }
        assert_eq!(check_clock(&out, VVENC_RATE, 2_700_000), 12);

        // The final picture fits one TS packet. Keep all clock, timestamp
        // and CC fields while moving stuffing to Annex B trailing_zero_8bits
        // or omitting the video PES length (§2.4.3.7).
        let last_pid = if layered { TOP } else { BASE };
        let (seq, packet) = packets(&out[..tail * TS_PACKET_LEN])
            .enumerate()
            .filter(|(_, pkt)| pkt.pid.get() == last_pid && pkt.payload_unit_start_indicator)
            .last()
            .unwrap();
        let last = seq * TS_PACKET_LEN..(seq + 1) * TS_PACKET_LEN;
        let (header, picture) = PesHeader::decode_prefix(packet.payload.clone()).unwrap();
        assert_eq!(header.payload_len(), Some(picture.len()));
        for (unbounded, zeros) in [(false, 0), (false, 1), (true, 0), (true, 3)] {
            let mut pkt = packet.clone();
            let mut h = header.clone();
            h.pes_packet_length = if unbounded {
                0
            } else {
                h.pes_packet_length + zeros as u16
            };
            pkt.adaptation_field.as_mut().unwrap().stuffing_len -= zeros;
            let mut payload = h.encode_to_bytes().unwrap().to_vec();
            payload.extend_from_slice(&picture);
            payload.resize(payload.len() + zeros, 0);
            pkt.payload = Bytes::from(payload);
            out[last.clone()].copy_from_slice(&pkt.encode_to_bytes().unwrap());
            let frame = check_audio_tail(&out, &units, tail, layered || unbounded);
            let source = frame.vvc_source.unwrap();
            assert_eq!(source.pes.len(), 1);
            assert_eq!(source.pes[0].header, h);
            assert_eq!(source.pes[0].pes_range, 0..picture.len() + zeros);
            assert_eq!(
                source.nals.last().unwrap().packet.end,
                picture.len() + zeros
            );
            assert_eq!(&frame.packet_seqs[..], &[seq as u64]);
        }
    }
}

fn check_audio_tail(
    out: &[u8],
    units: &[VvcAccessUnit],
    tail: usize,
    waits_for_pcr: bool,
) -> DemuxedFrame {
    let mut reader = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
        strict_eof: true,
        ..Default::default()
    });
    let mut video = Vec::new();
    let mut audio = 0;
    // Check every packet, including the pause window (62–72 and 83).
    // The two PCR intervals cross the final deadlines in one or two steps.
    let (packets, trailing) = out.as_chunks::<TS_PACKET_LEN>();
    assert!(trailing.is_empty());
    for (i, bytes) in packets.iter().enumerate() {
        reader
            .push_bytes_traced(bytes, |event| {
                if let DemuxTraceEvent::Frame(frame) = event {
                    match frame.frame {
                        MediaFrame::Video { .. } => video.push(*frame),
                        MediaFrame::Audio { .. } => audio += 1,
                        _ => {}
                    }
                }
            })
            .unwrap();
        if i + 1 < tail {
            continue;
        }
        let clock = mpeg2_formats::signed_mod33_diff(reader.latest_pcr().unwrap().base, ORIGIN);
        // Only a complete single-PID PES already delimited picture 11.
        let due = if clock >= 41_250 {
            12
        } else if waits_for_pcr && clock < 37_500 {
            10
        } else {
            11
        };
        assert_eq!(video.len(), due, "packet {}", i + 1);
        let pending = (due < 12).then(|| ticks_to_ns_u64(due as i128 * 3750).unwrap());
        assert_eq!(reader.pending_vvc_dts_ns(), pending, "packet {}", i + 1);
        assert_eq!(reader.pending_vvc_packet_seqs().count(), 12 - due);
    }
    assert_eq!((video.len(), audio), (12, 149));
    assert_eq!(reader.total_buffered_bytes(), 0);
    assert_eq!(reader.cc_discontinuities(), 0);
    for (i, frame) in video.iter().enumerate() {
        assert_eq!(frame.dts_ticks_rel, i as u64 * 3750);
        assert_eq!(frame.pts_ticks_rel, (POC[i] + 8) * 3750);
        assert_delivered_picture(picture(frame), &units[i]);
    }
    reader
        .finish_eof_traced(|e| assert!(!matches!(e, DemuxTraceEvent::Frame(_))))
        .unwrap();
    video.pop().unwrap()
}

#[test]
fn single_and_multiple_pids_keep_one_clock_through_audio_psi_and_segments() {
    let units = access_units(B);
    let audio = audio_config();
    let gaps = [
        0, 3000, 6000, 9000, 14400, 31800, 35000, 38000, 41000, 45000, 48000, 51500,
    ];
    for layout in [
        None,
        Some(plan(&[(BASE, 0, 5)])),
        Some(plan(&[(BASE, 0, 0), (MID, 1, 4), (TOP, 5, 5)])),
    ] {
        let cfg = MpegTsMuxConfig {
            pcr_interval_ns: 40_000_000,
            pat_pmt_interval_ns: 80_000_000,
            ..config()
        };
        let mut mux = MpegTsMuxPlan::try_new(cfg, layout).unwrap().muxer();
        let mut out = BytesMut::new();
        for group in 0..2 {
            if group != 0 {
                mux.mark_segment_boundary();
            }
            for (i, unit) in units.iter().enumerate() {
                let dts = group * 59_000 + gaps[i];
                let pts = dts + (POC[i] + 8 - i as u64) * 3000;
                // Each write uses a new buffer, as in a streaming sink.
                let mut next = BytesMut::new();
                if group == 0 && i == 1 {
                    mux.push_frame(&audio, &mut next).unwrap();
                }
                if dts != 0 {
                    mux.push_frame(&aac(dts - 500), &mut next).unwrap();
                    out.extend_from_slice(&next.split());
                }
                mux.push_frame(&video(unit, pts, dts), &mut next).unwrap();
                out.extend_from_slice(&next);
            }
        }
        assert_eq!(check_clock(&out, VVENC_RATE, 1_080_000), 24);
        let frames = demux(&out);
        assert_eq!(
            frames
                .iter()
                .filter(|f| matches!(f.frame, MediaFrame::Audio { .. }))
                .count(),
            23
        );
        let video = frames
            .iter()
            .filter(|f| matches!(f.frame, MediaFrame::Video { .. }))
            .collect::<Vec<_>>();
        assert_eq!(video.len(), 24);
        for (i, f) in video.iter().enumerate() {
            assert_eq!(f.dts_ticks_rel, (i / 12) as u64 * 59_000 + gaps[i % 12]);
            assert_eq!(&picture(f).units()[1..], units[i % 12].units());
        }
    }
}

#[test]
fn impossible_clock_rate_or_padding_budget_does_not_commit_any_bytes_or_state() {
    let tiny_interval = MpegTsMuxConfig {
        pcr_interval_ns: 1,
        ..config()
    };
    let mut ordinary = MpegTsMuxer::new(tiny_interval).unwrap();
    let mut out = BytesMut::new();
    let header = announce(&access_units(B)[0]);
    let error = ordinary.push_frame(&header, &mut out).unwrap_err();
    assert!(matches!(
        error,
        MpegTsAdapterError::UnsupportedVvc { pid: BASE, .. }
    ));
    assert_eq!(
        ordinary.video_rejection(&header, &error),
        Some(mpegts_adapter::VideoRejection::Transport)
    );
    assert!(out.is_empty());
    assert!(matches!(
        MpegTsMuxer::new_with_vvc_temporal_plan(tiny_interval, plan(&[(BASE, 0, 5)])),
        Err(MpegTsAdapterError::InvalidConfig(_))
    ));
    check_clock_rollback(|| MpegTsMuxer::new(config()).unwrap());
    check_clock_rollback(muxer);
}

fn check_clock_rollback(build: impl Fn() -> MpegTsMuxer) {
    let units = access_units(B);
    let mut out = BytesMut::new();
    let idr = video(&units[0], 0, 0);
    let mut mux = build();
    mux.push_frame(&idr, &mut out).unwrap();
    let prefix = out.clone();
    // A four-packet IDR cannot fit in one 90 kHz tick, nor may an
    // arbitrary time jump expand into unbounded adaptation-only packets.
    for (unit, ticks) in [
        (&units[1], 0),
        (&units[1], 1 << 32),
        (&units[0], 1),
        (&units[1], 11 * 90_000),
        (&units[0], 3600 * 90_000),
    ] {
        let frame = video(unit, ticks, ticks);
        let error = mux.push_frame(&frame, &mut out).unwrap_err();
        assert!(
            matches!(error, MpegTsAdapterError::UnsupportedVvc { pid: BASE, .. }),
            "DTS {ticks}"
        );
        assert_eq!(
            mux.video_rejection(&frame, &error),
            Some(mpegts_adapter::VideoRejection::Transport)
        );
        assert_eq!(out, prefix);
    }
    let second = video(&units[1], 12_000, 3_000);
    mux.push_frame(&second, &mut out).unwrap();
    let mut expected = BytesMut::new();
    let mut clean = build();
    clean.push_frame(&idr, &mut expected).unwrap();
    clean.push_frame(&second, &mut expected).unwrap();
    assert_eq!(out, expected);
    assert_eq!(check_clock(&out, VVENC_RATE, 2_700_000), 2);
}

#[test]
fn long_first_pes_drains_at_the_signalled_rate_and_respects_cpb_capacity() {
    use codec_vvc::{VvcNalUnit, VvcNaluHeader};
    let key = &access_units(B)[0];
    let filled = |length| {
        let mut nals = key.clone().into_nals();
        let mut payload = vec![0xff; length];
        payload.push(0x80);
        nals.push(
            VvcNalUnit::try_new(VvcNaluHeader::new(VvcNaluType::FdNut), payload.into()).unwrap(),
        );
        VvcAccessUnit::try_new(None, nals).unwrap()
    };
    let mut mux = MpegTsMuxer::new_with_vvc_temporal_plan(
        MpegTsMuxConfig {
            pcr_interval_ns: 40_000_000,
            ..config()
        },
        plan(&[(BASE, 0, 5)]),
    )
    .unwrap();
    let mut out = BytesMut::new();
    // The 385,000-bit CPB fits the smaller picture only. Its first
    // PES spans several seconds and requires in-PES clock packets.
    assert!(matches!(
        mux.push_frame(&video(&filled(49_000), 0, 0), &mut out),
        Err(MpegTsAdapterError::UnsupportedVvc {
            pid: BASE,
            reason: "VVC elementary stream buffer would overflow"
        })
    ));
    assert!(out.is_empty());
    let unit = filled(47_000);
    mux.push_frame(&video(&unit, 0, 0), &mut out).unwrap();
    assert_eq!(check_clock(&out, VVENC_RATE, 1_080_000), 1);
    assert_eq!(&picture(&demux(&out)[1]).units()[1..], unit.units());
}

#[test]
fn a_new_segment_cannot_hide_a_previously_transmitted_audio_clock() {
    check_audio_clock(MpegTsMuxer::new(config()).unwrap());
    check_audio_clock(muxer());
}

fn check_audio_clock(mut mux: MpegTsMuxer) {
    let mut out = BytesMut::new();
    mux.push_frame(&audio_config(), &mut out).unwrap();
    mux.push_frame(&aac(90_000), &mut out).unwrap();
    assert_eq!(pmt(&out).pcr_pid, config().audio_pid);
    let first = out.clone();
    let emitted = packets(&out)
        .find_map(|p| p.adaptation_field?.pcr)
        .unwrap()
        .base;
    let first_ticks = (emitted + (1 << 33) - ORIGIN) % (1 << 33);
    assert!((1..90_000).contains(&first_ticks));
    mux.mark_segment_boundary();
    let key = &access_units(B)[0];
    for ticks in [0, first_ticks - 1, first_ticks, 12 * 90_000] {
        assert!(matches!(
            mux.push_frame(&video(key, ticks, ticks), &mut out),
            Err(MpegTsAdapterError::UnsupportedVvc { pid: BASE, .. })
        ));
        assert_eq!(out, first);
    }
    mux.push_frame(&video(key, 90_000, 90_000), &mut out)
        .unwrap();
    assert_eq!(pmt(&out[first.len()..]).pcr_pid, config().video_pid);
    let pcrs = packets(&out)
        .filter_map(|p| p.adaptation_field?.pcr.map(|clock| clock.ticks_27mhz()))
        .collect::<Vec<_>>();
    assert_eq!(pcrs[0], emitted * 300);
    let wrap = (1u64 << 33) * 300;
    assert!(
        pcrs.windows(2)
            .all(|p| (1..=2_700_000).contains(&((p[1] + wrap - p[0]) % wrap)))
    );
}

const VTM_HRD: &[u8] = include_bytes!("../../../codec/vvc/tests/vtm-hrd-6.vvc");

// VTM 24.0 at 30 Hz, BP/PT output lead four pictures. The second
// removal crosses the 33-bit wrap while the PTSs are reordered.
fn timed_vvc(split: bool, retry: bool) -> BytesMut {
    let mut mux = if split {
        MpegTsMuxer::new_with_vvc_temporal_plan(config(), plan(&[(BASE, 0, 2), (TOP, 3, 4)]))
            .unwrap()
    } else {
        MpegTsMuxer::new(config()).unwrap()
    };
    let mut out = BytesMut::new();
    let units = access_units(VTM_HRD);
    assert_eq!(units.len(), 6);
    for (i, (unit, poc)) in units.iter().zip([0, 4, 2, 1, 3, 5]).enumerate() {
        let (pts, dts) = ((poc + 4) * 3000, i as u64 * 3000);
        if retry {
            for (p, d, reason) in [(pts + 7, dts, "VVC PTS"), (pts, dts + 7, "VVC DTS")] {
                if i == 0 && d != dts {
                    continue;
                }
                let before = out.clone();
                let err = mux.push_frame(&video(unit, p, d), &mut out).unwrap_err();
                assert!(
                    matches!(err,MpegTsAdapterError::UnsupportedVvc{reason: why,..} if why.contains(reason)),
                    "{err:?}"
                );
                assert_eq!(out, before);
            }
        }
        mux.push_frame(&video(unit, pts, dts), &mut out).unwrap();
    }
    out
}

#[test]
fn au_timing_checks_the_emitted_pes_before_committing_any_pid() {
    for split in [false, true] {
        let clean = timed_vvc(split, false);
        assert_eq!(
            demux(&clean)
                .iter()
                .filter(|f| f.vvc_source.is_some() && matches!(f.frame, MediaFrame::Video { .. }))
                .count(),
            6
        );
        assert_eq!(clean, timed_vvc(split, true));
    }
}

const LOW_DELAY: &[u8] = include_bytes!("../../../codec/vvc/tests/vtm-hrd-low-delay.vvc");
const TICK: u64 = 150; // 90 kHz / 600 Hz

fn demux_from_origin(stream: &[u8], origin: i128) -> Result<Vec<MediaFrame>, MpegTsAdapterError> {
    let mut reader = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
        strict_eof: true,
        ..Default::default()
    });
    reader.set_origin_ticks(origin);
    let mut frames = Vec::new();
    reader.push_bytes(stream, &mut frames)?;
    reader.finish_eof(&mut frames)?;
    Ok(frames)
}

#[test]
fn low_delay_vvc_uses_nominal_pes_and_actual_media_times() {
    // VCL-only, 128 kbit/s and a 900/90000 s initial delay. AU 1's
    // nominal removal is at 15 ms, exactly 240 bytes from the start.
    // Move one byte of FD_NUT into Annex B framing, leaving both PTs
    // and total size unchanged: 106 + 135 bytes becomes 106 + 134.
    let mut on_time = LOW_DELAY.to_vec();
    assert_eq!(&on_time[536..541], &[0xff, 0x80, 0, 0, 1]);
    on_time[536..538].copy_from_slice(&[0x80, 0]);
    // Also delay output of the same late AU by one additional tick.
    let mut displayed = LOW_DELAY.to_vec();
    assert_eq!(displayed[394], 0);
    displayed[394] = 0x10;
    for (units, second, wrong) in [
        (access_units(LOW_DELAY), (4, 4), 3),
        (access_units(on_time), (3, 3), 4),
        (access_units(displayed), (4, 5), 3),
    ] {
        let times = [(0, 0), second, (6, 7), (9, 9), (12, 12), (15, 15), (18, 18)]
            .map(|(d, p)| (d * TICK, p * TICK));
        assert_eq!(units.len(), times.len());
        for layout in [None, Some(plan(&[(BASE, 0, 0)]))] {
            let mut mux = MpegTsMuxPlan::try_new(config(), layout).unwrap().muxer();
            let mut out = BytesMut::new();
            for (i, (unit, (dts, pts))) in units.iter().zip(times).enumerate() {
                let conflict = match i {
                    1 => Some((wrong * TICK, "VVC DTS")),
                    2 => Some((dts, "VVC PTS")),
                    _ => None,
                };
                if let Some((stamp, kind)) = conflict {
                    let before = out.clone();
                    let error = mux
                        .push_frame(&video(unit, stamp, stamp), &mut out)
                        .unwrap_err();
                    assert!(
                        matches!(error, MpegTsAdapterError::UnsupportedVvc { pid: BASE, reason } if reason.contains(kind)),
                        "{error:?}"
                    );
                    assert_eq!(out, before);
                }
                mux.push_frame(&video(unit, pts, dts), &mut out).unwrap();
            }
            // Single-layer Main 10 level 2, no NAL HRD schedule.
            assert_eq!(check_clock(&out, 1_500 * 1_100, 2_700_000), units.len());
            let frames = demux(&out);
            let mut pictures = frames
                .iter()
                .filter(|f| matches!(f.frame, MediaFrame::Video { .. }));
            for (i, (unit, (media_dts, media_pts))) in units.iter().zip(times).enumerate() {
                let frame = pictures.next().unwrap();
                assert_eq!(
                    frame.frame.get_decode_timestamp_ns(),
                    ticks_to_ns_u64(media_dts.into()).unwrap()
                );
                assert_eq!(
                    frame.frame.get_presentation_timestamp_ns(),
                    ticks_to_ns_u64(media_pts.into()).unwrap()
                );
                let dts = i as u64 * 3 * TICK;
                let pts = dts + (media_pts - media_dts);
                assert_eq!((frame.dts_ticks_rel, frame.pts_ticks_rel), (dts, pts));
                assert!(picture(frame).units().ends_with(unit.units()));
                let h = &frame.vvc_source.as_ref().unwrap().pes[0].header;
                assert_eq!(h.pts.unwrap().get(), (ORIGIN + pts) % (1 << 33));
                assert_eq!(
                    h.dts.map(|d| d.get()),
                    (pts != dts).then_some((ORIGIN + dts) % (1 << 33))
                );
            }
            assert!(pictures.next().is_none());
            // An audio anchor can suppress the buffering-period AU.
            // Its CPB arrival state still determines AU 1's actual time.
            let audio_origin = i128::from(ORIGIN + 2 * TICK);
            let from_audio = demux_from_origin(&out, audio_origin).unwrap();
            let reached = from_audio
                .iter()
                .filter(|frame| matches!(frame, MediaFrame::Video { .. }));
            assert_eq!(
                reached
                    .map(MediaFrame::get_decode_timestamp_ns)
                    .collect::<Vec<_>>(),
                times[1..]
                    .iter()
                    .map(|&(dts, _)| ticks_to_ns_u64((dts - 2 * TICK).into()).unwrap())
                    .collect::<Vec<_>>()
            );
            // A one-tick slip in the PES contradicts the nominal
            // schedule, even when it matches the actual decoder time.
            let (index, mut packet) = packets(&out)
                .enumerate()
                .filter(|(_, p)| p.pid.get() == BASE && p.payload_unit_start_indicator)
                .nth(1)
                .unwrap();
            let (mut h, body) = PesHeader::decode_prefix(packet.payload.clone()).unwrap();
            let why = if h.dts.is_some() {
                "VVC PTS"
            } else {
                "VVC DTS"
            };
            h.pts = Some(mpegts_formats::Timestamp33::new_masked(
                h.pts.unwrap().get() + TICK,
            ));
            let mut bytes = h.encode_to_bytes().unwrap().to_vec();
            bytes.extend_from_slice(&body);
            packet.payload = bytes.into();
            out[index * TS_PACKET_LEN..(index + 1) * TS_PACKET_LEN]
                .copy_from_slice(&packet.encode_to_bytes().unwrap());
            check_received_timing_error(&out, BASE, why, 1);
            assert!(matches!(
                demux_from_origin(&out, audio_origin),
                Err(MpegTsAdapterError::UnsupportedVvc { pid: BASE, reason }) if reason.contains(why)
            ));
        }
    }
}

#[test]
fn a_low_delay_sps_alone_cannot_adjust_external_timestamps() {
    // Remove the BP and PT messages, retaining SPS, VCL and filler.
    let mut assembler = VvcAccessUnitAssembler::default();
    let mut units = Vec::new();
    for item in VvcAnnexB::decode_exact(LOW_DELAY).unwrap().units() {
        if item.nal.header().nal_unit_type != VvcNaluType::PrefixSeiNut {
            units.extend(assembler.push(item.nal.clone(), ()).unwrap());
        }
    }
    units.extend(assembler.finish().unwrap());
    assert!(units[0].config().has_low_delay_hrd());
    let mut mux = MpegTsMuxer::new(config()).unwrap();
    let mut out = BytesMut::new();
    for (unit, stamp) in units.iter().zip([0, 525]) {
        mux.push_frame(&video(unit, stamp, stamp), &mut out)
            .unwrap();
    }
    let frames = demux(&out);
    let last = frames.last().unwrap();
    assert_eq!(last.pts_ticks_rel, 525);
    assert_eq!(
        last.frame.get_presentation_timestamp_ns(),
        ticks_to_ns_u64(525).unwrap()
    );
}

#[test]
fn initial_low_delay_preserves_audio_phase_across_zero_and_wrap() {
    // At 128 kbit/s, 161 bytes miss the initial 10 ms deadline by
    // one byte. AU 0 alone slips. Preserve the following media phase
    // even if the first nominal DTS precedes the common audio origin.
    let mut data = LOW_DELAY.to_vec();
    let mut filler: Vec<_> = data.drain(437..538).collect();
    filler.drain(5..48);
    data.splice(327..327, filler);
    let units = access_units(data);
    for offset in [0, TICK, 2 * TICK] {
        let mut mux = MpegTsMuxer::new(MpegTsMuxConfig {
            base_timestamp_ticks: 0,
            ..config()
        })
        .unwrap();
        let mut out = BytesMut::new();
        mux.push_frame(&audio_config(), &mut out).unwrap();
        mux.push_frame(&aac(0), &mut out).unwrap();
        for (i, (unit, dt)) in units.iter().zip([0, 2, 5, 8, 11, 14, 17]).enumerate() {
            let dts = offset + dt * TICK;
            let pts = dts + u64::from(i == 2) * TICK;
            mux.push_frame(&video(unit, pts, dts), &mut out).unwrap();
        }
        assert_eq!(check_clock(&out, 1_500 * 1_100, 2_700_000), units.len());
        let frames = demux(&out);
        let audio = frames
            .iter()
            .find(|f| matches!(f.frame, MediaFrame::Audio { .. }))
            .unwrap();
        assert_eq!(audio.frame.get_decode_timestamp_ns(), 0);
        let config = frames
            .iter()
            .find(|f| f.is_synthesized_config && f.pid.get() == BASE)
            .unwrap();
        assert_eq!(
            config.frame.get_decode_timestamp_ns(),
            ticks_to_ns_u64(offset.into()).unwrap()
        );
        let mut pics = frames
            .iter()
            .filter(|f| matches!(f.frame, MediaFrame::Video { .. }));
        for (i, dt) in [0, 2, 5, 8, 11, 14, 17].into_iter().enumerate() {
            let frame = pics.next().unwrap();
            let h = &frame.vvc_source.as_ref().unwrap().pes[0].header;
            let nominal = offset + (1 << 33) + i as u64 * 3 * TICK - TICK;
            assert_eq!(h.dts.or(h.pts).unwrap().get(), nominal % (1 << 33));
            assert_eq!(frame.dts_ticks_rel, nominal.saturating_sub(1 << 33));
            assert_eq!(
                frame.frame.get_decode_timestamp_ns(),
                ticks_to_ns_u64((offset + dt * TICK).into()).unwrap()
            );
        }
        assert!(pics.next().is_none());
    }
}

#[test]
fn low_delay_applies_the_preroll_limit_after_the_removal_adjustment() {
    // Keep the 106 VCL bytes of the first IDR and its picture hash.
    // At 320 bit/s it arrives at 2.65 s. A BP delay of 13500/90000 s
    // gives exactly 1500 late ticks at 600 Hz under H.266 (1608).
    let mut data = LOW_DELAY[..385].to_vec();
    data.extend_from_slice(&LOW_DELAY[LOW_DELAY.len() - 5..]); // EOB
    assert_eq!(&data[160..163], &[4, 14, 16]);
    data[161..163].copy_from_slice(&[0xd2, 0xf0]);
    assert_eq!(&data[126..129], &[0, 0xfa, 0]);
    data.splice(126..129, [0xa0]); // bit_rate_value_minus1 = 4
    let mut mux = MpegTsMuxer::new(MpegTsMuxConfig {
        base_timestamp_ticks: 0,
        ..config()
    })
    .unwrap();
    let mut out = BytesMut::new();
    mux.push_frame(&video(&access_units(data)[0], 0, 0), &mut out)
        .unwrap();
    let alone = demux(&out);
    assert_eq!(alone[1].frame.get_decode_timestamp_ns(), 2_500_000_000);

    // Pair with an audio rendition that already established its epoch.
    let paired = |origin| demux_from_origin(&out, origin);
    let frames = paired(0).unwrap();
    assert!(matches!(
        frames.as_slice(),
        [MediaFrame::VideoConfig { .. }, MediaFrame::Video { .. }]
    ));
    for frame in frames {
        assert_eq!(frame.get_decode_timestamp_ns(), 0);
        assert_eq!(frame.get_presentation_timestamp_ns(), 0);
    }
    assert!(paired(180_000).unwrap().is_empty());
    assert!(matches!(
        paired(180_001),
        Err(MpegTsAdapterError::TimestampOutOfRange)
    ));
}

#[test]
fn a_fractional_low_delay_tick_is_not_rounded_before_the_pes_boundary() {
    // 45_120 / 27 MHz = 150.4 PES ticks. Round 601.6 - 150.4 to 451
    // once. Separate rounding would give 602 - 150. At 150.3 ticks
    // a received PES at 450 is within one tick of 450.9. Re-recording
    // its actual 600.3 must not compare a rounded 600 against 601.2.
    for (slot, tick, media, wire) in [
        ([0xc1, 0], 45_120u64, 4 * 45_120u64, 451u64),
        ([0xc0, 0x88], 45_090, 450 * 300 + 45_090, 450),
    ] {
        let mut data = LOW_DELAY.to_vec();
        assert_eq!(&data[118..120], &[0xbf, 0x20]);
        data[118..120].copy_from_slice(&slot);
        let units = access_units(data);
        let mut mux = MpegTsMuxer::new(config()).unwrap();
        let mut out = BytesMut::new();
        mux.push_frame(&video(&units[0], 0, 0), &mut out).unwrap();
        let mut late = video(&units[1], 0, 0);
        late.set_presentation_timestamp_ns(media * 1_000 / 27);
        late.set_decode_timestamp_ns(media * 1_000 / 27);
        if tick == 45_090 {
            // 600.15 differs from 601.2 by more than one PES tick.
            // Both projections would round to 450 in the PES.
            let mut invalid = late.clone();
            invalid.set_presentation_timestamp_ns((600 * 300 + 45) * 1_000 / 27);
            let before = out.clone();
            assert!(matches!(mux.push_frame(&invalid, &mut out),
                Err(MpegTsAdapterError::UnsupportedVvc { reason, .. })
                    if reason.contains("VVC PTS conflicts with actual")));
            assert_eq!(out, before);
        }
        mux.push_frame(&late, &mut out).unwrap();
        let received = demux(&out);
        let last = received.last().unwrap();
        assert_eq!((last.dts_ticks_rel, last.pts_ticks_rel), (wire, wire));
        assert_eq!(
            last.frame.get_decode_timestamp_ns(),
            (wire * 300 + tick) * 1_000 / 27
        );

        let mut recording = MpegTsMuxer::new(config()).unwrap();
        let mut bytes = BytesMut::new();
        for frame in received {
            recording.push_frame(&frame.frame, &mut bytes).unwrap();
        }
        assert_eq!(demux(&bytes).last().unwrap().dts_ticks_rel, wire);
    }
}

#[test]
fn a_second_bp_cannot_reset_away_a_contradictory_increment() {
    // D.3.2: the PT advances six ticks from the previous T0 reference.
    // The original BP signals only one. Both series have identical PES clocks.
    let mut repeat = VTM_HRD.to_vec();
    assert_eq!(&repeat[255..258], &[1, 7, 2]);
    repeat[257] |= 5 << 2;
    for consistent in [false, true] {
        if consistent {
            assert_eq!(&repeat[229..231], &[0x80, 0x24]);
            repeat[229..231].copy_from_slice(&[0x81, 0x64]);
        }
        let units = access_units([VTM_HRD, &repeat].concat());
        assert_eq!(units.len(), 12);
        let mut mux =
            MpegTsMuxer::new_with_vvc_temporal_plan(config(), plan(&[(BASE, 0, 2), (TOP, 3, 4)]))
                .unwrap();
        let mut out = BytesMut::new();
        for (i, unit) in units.iter().enumerate() {
            let poc = [0, 4, 2, 1, 3, 5][i % 6] + (i / 6) as u64 * 6;
            let frame = video(unit, (poc + 4) * 3000, i as u64 * 3000);
            if i == 6 && !consistent {
                let before = out.clone();
                let err = mux.push_frame(&frame, &mut out).unwrap_err();
                assert!(
                    matches!(err, MpegTsAdapterError::UnsupportedVvc { reason, .. }
                    if reason.contains("BP increment")),
                    "{err:?}"
                );
                assert_eq!(out, before);
                break;
            }
            mux.push_frame(&frame, &mut out).unwrap();
        }
        assert_eq!(
            demux(&out)
                .iter()
                .filter(|f| matches!(f.frame, MediaFrame::Video { .. }))
                .count(),
            if consistent { 12 } else { 6 }
        );
        if consistent {
            // Keep the received PES timestamps and PTs intact. Revert just
            // the second BP's increment and verify the committed prefix.
            let bp = &repeat[223..231];
            let start = out.windows(bp.len()).position(|w| w == bp).unwrap();
            out[start..start + bp.len()].copy_from_slice(&VTM_HRD[223..231]);
            check_received_timing_error(&out, BASE, "BP increment", 6);
        }
    }
}

#[test]
fn pes_clock_survives_pairing_the_output_with_an_earlier_rendition() {
    for split in [false, true] {
        let raw = timed_vvc(split, false);
        let mut video = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
            strict_eof: true,
            ..Default::default()
        });
        let mut audio = MpegTsStreamDemuxEngine::new(Default::default());
        let mut frames = vec![];
        let mut paired = false;
        let (packets, tail) = raw.as_chunks::<TS_PACKET_LEN>();
        assert!(tail.is_empty());
        for packet in packets {
            video.push_bytes(packet, &mut frames).unwrap();
            if !paired && frames.iter().any(|f| matches!(f, MediaFrame::Video { .. })) {
                let earlier = video.origin_ticks().unwrap() - 10_000;
                audio.set_origin_ticks(earlier);
                video.pair_timelines(&mut audio);
                assert_eq!(video.origin_ticks(), Some(earlier));
                if let Some(pending) = video.pending_vvc_dts_ns() {
                    assert_eq!(pending, ticks_to_ns_u64(13_000).unwrap());
                }
                paired = true;
            }
        }
        video.finish_eof(&mut frames).unwrap();
        let ticks: Vec<_> = frames
            .iter()
            .filter_map(|frame| match frame {
                MediaFrame::Video { frame_info, .. } => {
                    Some((frame_info.timestamp.dts(), frame_info.timestamp.pts()))
                }
                _ => None,
            })
            .collect();
        assert!(paired);
        assert_eq!(ticks.len(), 6);
        for (i, poc) in [0, 4, 2, 1, 3, 5].into_iter().enumerate() {
            let shift = if i == 0 { 0 } else { 10_000 };
            assert_eq!(
                ticks[i],
                (
                    ticks_to_ns_u64(i as i128 * 3_000 + shift).unwrap(),
                    ticks_to_ns_u64((poc + 4) * 3_000 + shift).unwrap()
                ),
                "picture {i} split={split}"
            );
        }
    }
}

#[test]
fn pes_clock_checks_a_new_buffering_period_from_another_assembler() {
    use codec_vvc::VvcRandomAccess::{Cra, Gdr, Idr};
    // First picture as CRA and zero-recovery GDR, POC 1. Insert
    // two explicit empty RPLs, then realign. Stock VTM 24.0 verifies
    // the resulting picture hashes both in isolation and after the IDR.
    for (kind, header) in [
        (Idr, None),
        (
            Cra,
            Some([0x49, 0xc4, 4, 0x93, 0xff, 0xfe, 0xc0, 0xab, 0xe0]),
        ),
        (
            Gdr,
            Some([0x51, 0xd4, 6, 0x49, 0xff, 0xff, 0x60, 0x55, 0xf0]),
        ),
    ] {
        let mut data = VTM_HRD[..612].to_vec();
        if kind == Gdr {
            assert_eq!(data[13], 0x40);
            data[13] |= 0x80; // sps_gdr_enabled_flag
        }
        let mut mux = MpegTsMuxer::new(config()).unwrap();
        let mut out = BytesMut::new();
        let unit = &access_units(data.clone())[0];
        if let Some(header) = header {
            assert_eq!(data[330], 0x41);
            data.splice(330..338, header);
        }
        mux.push_frame(&video(unit, 12_000, 0), &mut out).unwrap();
        mux.mark_segment_boundary();
        let next = &access_units(data)[0];
        assert_eq!(next.random_access(), kind);
        let before = out.clone();
        let drift = mux
            .push_frame(&video(next, 21_000, 9_000), &mut out)
            .unwrap_err();
        assert!(
            matches!(drift, MpegTsAdapterError::UnsupportedVvc {reason,..} if reason.contains("VVC DTS")),
            "{drift:?}"
        );
        assert_eq!(out, before);
        mux.push_frame(&video(next, 15_000, 3_000), &mut out)
            .unwrap();
        assert_eq!(
            demux(&out)
                .iter()
                .filter(|f| matches!(f.frame, MediaFrame::Video { .. }))
                .count(),
            2
        );
    }
}

#[test]
fn pes_clock_allows_rounding_each_stamp_but_not_incremental_drift() {
    let units = access_units(VTM_HRD);
    let mut mux = MpegTsMuxer::new(config()).unwrap();
    let mut out = BytesMut::new();
    mux.push_frame(&video(&units[0], 12_000, 0), &mut out)
        .unwrap();
    mux.push_frame(&video(&units[1], 24_001, 3_001), &mut out)
        .unwrap();
    let before = out.clone();
    for (pts, dts) in [
        (18_002, 6_001),
        (18_001, 6_002),
        (17_998, 5_999),
        (17_999, 5_998),
    ] {
        assert!(matches!(
            mux.push_frame(&video(&units[2], pts, dts), &mut out),
            Err(MpegTsAdapterError::UnsupportedVvc { .. })
        ));
        assert_eq!(before, out);
    }
    mux.push_frame(&video(&units[2], 17_999, 5_999), &mut out)
        .unwrap();
    let frames = demux(&out);
    let clocks: Vec<_> = frames
        .iter()
        .filter(|f| matches!(f.frame, MediaFrame::Video { .. }))
        .map(|f| (f.pts_ticks_rel, f.dts_ticks_rel))
        .collect();
    assert_eq!(clocks, [(12_000, 0), (24_001, 3_001), (17_999, 5_999)]);
}

#[test]
fn au_timing_checks_the_received_pes_in_merged_decode_order() {
    use mpegts_formats::Timestamp33;
    for split in [false, true] {
        let clean = timed_vvc(split, false);
        let (i, packet) = packets(&clean)
            .enumerate()
            .filter(|(_, p)| matches!(p.pid.get(), BASE | TOP) && p.payload_unit_start_indicator)
            .nth(2)
            .unwrap();
        assert_eq!(packet.pid.get(), if split { TOP } else { BASE });
        for (decode, reason) in [(true, "VVC DTS"), (false, "VVC PTS")] {
            let mut damaged = clean.clone();
            let mut pkt = packet.clone();
            let (mut header, body) = PesHeader::decode_prefix(pkt.payload.clone()).unwrap();
            let time = if decode {
                &mut header.dts
            } else {
                &mut header.pts
            };
            *time = Some(Timestamp33::new_masked(time.unwrap().get() + 7));
            let mut bytes = header.encode_to_bytes().unwrap().to_vec();
            bytes.extend_from_slice(&body);
            pkt.payload = bytes.into();
            damaged[i * TS_PACKET_LEN..(i + 1) * TS_PACKET_LEN]
                .copy_from_slice(&pkt.encode_to_bytes().unwrap());
            check_received_timing_error(&damaged, pkt.pid.get(), reason, 2);
        }
    }
}

fn check_received_timing_error(damaged: &[u8], expected_pid: u16, reason: &str, prefix: usize) {
    let mut engine = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
        strict_eof: true,
        ..Default::default()
    });
    let mut frames = vec![];
    let err = engine
        .push_bytes(damaged, &mut frames)
        .and_then(|_| engine.finish_eof(&mut frames))
        .unwrap_err();
    assert!(
        matches!(err,MpegTsAdapterError::UnsupportedVvc{pid,reason:why} if pid == expected_pid && why.contains(reason)),
        "{err:?}"
    );
    assert_eq!(
        frames
            .iter()
            .filter(|f| matches!(f, MediaFrame::Video { .. }))
            .count(),
        prefix
    );
}

fn nal_hrd_pair(index: usize, segment: bool, excess: bool) -> Vec<VvcAccessUnit> {
    use codec_vvc::access::{VvcHrdInput, VvcTypeIIBytes};

    // The original Annex B samples arrive exactly at the AU 0 / AU 1
    // deadline. Shorten the corresponding FD so that writing the missing
    // AUD and new start codes will land exactly there or one byte beyond.
    let (source, mut remove, mut lengths): (&[u8], usize, _) = match index {
        0 => (
            include_bytes!("../../../codec/vvc/tests/vtm-hrd-nal-au0-eq.vvc"),
            7,
            [505, 160],
        ),
        1 => (
            include_bytes!("../../../codec/vvc/tests/vtm-hrd-nal-au1-eq.vvc"),
            13,
            [400, 279],
        ),
        _ => unreachable!(),
    };
    if segment {
        // Repeated SPS (127 bytes) and PPS (15 bytes) each need a
        // four-byte prefix in the second PES.
        remove += 150;
        lengths[1] -= 150;
    }
    let stream = VvcAnnexB::decode_exact(source).unwrap();
    let fd = stream
        .units()
        .iter()
        .filter(|u| u.nal.header().nal_unit_type == VvcNaluType::FdNut)
        .nth(index)
        .unwrap();
    let end = fd.nal_range.end - 1;
    let mut data = source.to_vec();
    assert!(
        data.drain(end - remove + usize::from(excess)..end)
            .all(|b| b == 0xff)
    );
    let mut reader = VvcAccessUnitAssembler::default();
    let mut units = Vec::new();
    for item in VvcAnnexB::decode_exact(Bytes::from(data)).unwrap().units() {
        units.extend(
            reader
                .push_input(VvcHrdInput::AnnexB(item.clone()), ())
                .unwrap(),
        );
    }
    units.extend(reader.finish().unwrap());
    assert_eq!(units.len(), 2);
    for (i, unit) in units.iter().enumerate() {
        assert_eq!(
            unit.type_ii_bytes(),
            Some(VvcTypeIIBytes::AnnexB(
                lengths[i] + u64::from(i == index && excess)
            ))
        );
    }
    units
}

fn check_nal_hrd_egress(index: usize, segment: bool) {
    // At 288 kbit/s, the 1280/90000 s initial delay admits 512 bytes,
    // followed by 180 more over the next three 600 Hz clock ticks.
    let valid = nal_hrd_pair(index, segment, false);
    let excess = nal_hrd_pair(index, segment, true);
    for layout in [Some(plan(&[(BASE, 0, 0)])), None] {
        let plan = MpegTsMuxPlan::try_new(config(), layout).unwrap();
        let mut clean = plan.muxer();
        let mut expected = BytesMut::new();
        for (i, (unit, tick)) in valid.iter().zip([0, 450]).enumerate() {
            if segment && i == 1 {
                clean.mark_segment_boundary();
            }
            clean
                .push_frame(&video(unit, tick, tick), &mut expected)
                .unwrap();
        }
        assert_eq!(check_clock(&expected, 288_000, 2_700_000), 2);
        let frames = demux(&expected);
        let sizes = frames
            .iter()
            .filter_map(|f| Some(f.vvc_source.as_ref()?.nals.last()?.packet.end))
            .collect::<Vec<_>>();
        assert_eq!(sizes, [[512, 166], [407, 285]][index]);
        // With the AUD already present the writer must neither insert
        // a duplicate nor charge any transport or parameter bytes twice.
        let mut replay = plan.muxer();
        let mut recorded = BytesMut::new();
        for (i, f) in frames
            .iter()
            .filter(|f| !f.is_synthesized_config)
            .enumerate()
        {
            if segment && i == 1 {
                replay.mark_segment_boundary();
            }
            replay.push_frame(&f.frame, &mut recorded).unwrap();
        }
        assert_eq!(recorded, expected);
        let mut mux = plan.muxer();
        let mut out = BytesMut::new();
        for (i, (unit, tick)) in valid.iter().zip([0, 450]).enumerate() {
            if segment && i == 1 {
                mux.mark_segment_boundary();
            }
            if i == index {
                let prefix = out.clone();
                if i == 1 {
                    // A segment boundary refreshes parameter sets. It does
                    // not release the PES clock from the preceding BP.
                    let drift = mux
                        .push_frame(&video(unit, tick, tick + 7), &mut out)
                        .unwrap_err();
                    assert!(
                        matches!(drift, MpegTsAdapterError::UnsupportedVvc {pid:BASE,reason} if reason.contains("VVC DTS")),
                        "{drift:?}"
                    );
                    assert_eq!(out, prefix);
                }
                let frame = video(&excess[i], tick, tick);
                let error = mux.push_frame(&frame, &mut out).unwrap_err();
                assert_eq!(
                    mux.video_rejection(&frame, &error),
                    Some(mpegts_adapter::VideoRejection::Transport),
                    "{error:?}"
                );
                assert!(
                    matches!(
                        error,
                        MpegTsAdapterError::UnsupportedVvc {
                            pid: BASE,
                            reason: "VVC coded picture buffer underflow"
                        }
                    ),
                    "{error:?}"
                );
                assert_eq!(out, prefix);
            }
            mux.push_frame(&video(unit, tick, tick), &mut out).unwrap();
        }
        assert_eq!(out, expected);
    }
}

#[test]
fn nal_hrd_keeps_a_previously_transmitted_suffix_aps() {
    use codec_vvc::{VvcNalUnit, VvcNaluHeader};
    let mut nals = access_units(VTM).remove(0).into_nals();
    let mut first = nals.clone();
    let suffix = VvcNalUnit::try_new(
        VvcNaluHeader::new(VvcNaluType::SuffixApsNut),
        nals.remove(3).payload().clone(),
    )
    .unwrap();
    first.push(suffix.clone());
    let first = VvcAccessUnit::try_new(None, first).unwrap();
    set_vtm_hrd(&mut nals, &[0x83, 0x4e, 0, 0x20, 0, 0, 0x20, 0, 0x10]);
    let second = VvcAccessUnit::try_new(Some(first.config_after_picture().unwrap()), nals).unwrap();
    assert!(second.required_suffix_aps().next().is_some());
    for layout in [Some(plan(&[(BASE, 0, 0)])), None] {
        let mut mux = MpegTsMuxPlan::try_new(config(), layout).unwrap().muxer();
        let mut out = BytesMut::new();
        mux.push_frame(&video(&first, 0, 0), &mut out).unwrap();
        mux.push_frame(&announce(&second), &mut out).unwrap();
        mux.push_frame(&video(&second, 3000, 3000), &mut out)
            .unwrap();
        assert!(picture(demux(&out).last().unwrap()).references_aps(&suffix));
    }
}

#[test]
fn nal_hrd_transmits_the_external_sublayer_used_by_the_pes_clock() {
    #[path = "../../../codec/vvc/tests/support/hrd.rs"]
    mod hrd;
    // VTM 24.0: remove the T2 OPI and make the selection externally.
    // Reading the default T4 PT instead would give DTS 1 instead of 16,
    // 8 or 4, and a four-tick output delay instead of eight for T1/T2.
    let stream = access_units(Bytes::from(hrd::corrected_t2().to_vec()));
    for partial in [None, Some(0xa8), Some(0xbb)] {
        for (tid, step, lead) in [(0, 16, 4), (1, 8, 8), (2, 4, 8)] {
            let mut asm = VvcAccessUnitAssembler::default()
                .with_operating_limits(None, Some(tid))
                .unwrap();
            let units: Vec<_> = stream
                .iter()
                .filter(|au| au.temporal_id() <= tid)
                .take(2)
                .map(|src| {
                    for (nal, ()) in src.units() {
                        if nal.header().nal_unit_type != VvcNaluType::OpiNut {
                            assert!(asm.push(nal.clone(), ()).unwrap().is_none());
                        } else if let Some(payload) = partial {
                            // OLS 0 only. 0xbb appends the extension bits 101.
                            let opi = codec_vvc::VvcNalUnit::decode_exact(&[0, 0x61, payload][..])
                                .unwrap();
                            assert!(asm.push(opi, ()).unwrap().is_none());
                        }
                    }
                    asm.finish_access_unit().unwrap().unwrap()
                })
                .collect();
            assert!(
                units[0]
                    .config()
                    .general_timing_hrd()
                    .unwrap()
                    .general_nal_hrd_params_present_flag
            );
            for layout in [None, Some(plan(&[(BASE, 0, tid)]))] {
                let mut mux = MpegTsMuxPlan::try_new(config(), layout).unwrap().muxer();
                let mut out = BytesMut::new();
                mux.push_frame(&video(&units[0], lead * 3000, 0), &mut out)
                    .unwrap();
                let before = out.clone();
                let pts = (16 + lead) * 3000;
                assert!(
                    mux.push_frame(&video(&units[1], pts, 3000), &mut out)
                        .is_err()
                );
                assert_eq!(out, before);
                mux.push_frame(&video(&units[1], pts, step * 3000), &mut out)
                    .unwrap();
                let decoded = demux(&out);
                let pictures = decoded
                    .iter()
                    .filter(|f| matches!(f.frame, MediaFrame::Video { .. }))
                    .map(picture)
                    .collect::<Vec<_>>();
                assert_eq!(pictures.len(), units.len());
                let opi = pictures[0]
                    .units()
                    .iter()
                    .filter(|(n, ())| n.header().nal_unit_type == VvcNaluType::OpiNut)
                    .map(|(n, ())| n)
                    .collect::<Vec<_>>();
                assert_eq!(opi.len(), 1);
                if partial == Some(0xbb) {
                    assert_eq!(opi[0].payload().as_ref(), &[0xe3 | ((tid + 1) << 2), 0x60]);
                }
                for (received, source) in pictures.into_iter().zip(&units) {
                    assert_eq!(received.operating_point().highest_tid(), tid);
                    assert_eq!(received.config(), source.config());
                }
            }
        }
    }
}

fn late_opi(p: u8) -> Vec<VvcAccessUnit> {
    // Htid+1 = 0 restricts the first CVS to immediate refresh. The second starts
    // without an OPI. Its CRA carries that CVS's first declaration.
    let src = access_units(CRA);
    let mut asm = VvcAccessUnitAssembler::default();
    let mut aus = Vec::new();
    for (i, payload) in [
        (0, Some(0x42)),
        (0, None),
        (16, Some(p)),
        (16, Some(p)),
        (16, None),
    ] {
        let mut nals = src[i].clone().into_nals();
        if let Some(p) = payload {
            let at = usize::from(nals[0].header().nal_unit_type == VvcNaluType::AudNut);
            nals.insert(
                at,
                codec_vvc::VvcNalUnit::decode_exact(&[0, 0x61, p][..]).unwrap(),
            );
        }
        for nal in nals {
            assert!(asm.push(nal, ()).unwrap().is_none());
        }
        aus.push(asm.finish_access_unit().unwrap().unwrap());
    }
    aus
}

#[test]
fn late_partial_opi_preserves_the_inherited_tid_on_refresh() {
    check_late_opi(0xa8);
}
#[test]
fn late_wider_opi_cannot_change_the_cold_start_tid() {
    check_late_opi(0x52);
}

#[test]
fn inherited_zero_allows_a_later_opi_to_describe_the_whole_cvs() {
    check_late_opi(0x4a);
}

#[test]
fn late_opi_preserves_extension_bits_and_checks_the_original_before_rewriting() {
    let mut history = codec_vvc::access::VvcOpiHistory::default();
    // htid+1 = 2, extension flag, one zero extension data bit, stop bit.
    let aus = late_opi(0x55);
    for au in &aus[..2] {
        history.advance(au).unwrap();
    }
    let written = history.advance(&aus[2]).unwrap().unwrap();
    assert_eq!(written.payload().as_ref(), &[0xe6, 0x80]);
    history.start_segment();
    // A wider source indication would yield the same narrowed payload.
    // A different extension would have the same known syntax fields.
    for changed in [0x5d, 0x57] {
        assert!(history.advance(&late_opi(changed)[3]).is_err());
    }
    let replay = history.advance(&aus[4]).unwrap().unwrap();
    assert_eq!(replay.payload(), written.payload());
    assert_eq!(
        history.advance(&aus[3]).unwrap().unwrap().payload(),
        written.payload()
    );
}

#[test]
fn incompatible_extension_cannot_commit_a_late_declaration_after_a_segment_join() {
    let mut history = codec_vvc::access::VvcOpiHistory::default();
    let aus = late_opi(0x52);
    history.advance(&aus[0]).unwrap();
    history.start_segment();
    let inserted = history.advance(&aus[1]).unwrap().unwrap();
    // No extension was known at this join. Do not publish two different
    // OPI payloads in the same CVS or bind the rejected source fields.
    assert!(history.advance(&late_opi(0x55)[2]).is_err());
    assert_eq!(
        history.advance(&aus[2]).unwrap().unwrap().payload(),
        inserted.payload()
    );
}

fn check_late_opi(p: u8) {
    let aus = late_opi(p);
    assert_eq!(
        aus.iter()
            .map(|au| au.operating_point().htid_plus1())
            .collect::<Vec<_>>(),
        if p == 0xa8 {
            [0, 0, 0, 0, 0]
        } else {
            [0, 0, 1, 1, 1]
        }
    );
    for join in [Some(4), Some(3), Some(2), Some(1), None] {
        for layout in [None, Some(plan(&[(BASE, 0, 0)]))] {
            let mut mux = MpegTsMuxPlan::try_new(config(), layout).unwrap().muxer();
            let mut out = BytesMut::new();
            let mut offset = None;
            for (i, au) in aus.iter().enumerate() {
                if Some(i) == join {
                    offset = Some(out.len());
                    mux.mark_segment_boundary();
                }
                // Space successive random access pictures for the level 1 TS buffer.
                let t = i as u64 * 9_000;
                mux.push_frame(&video(au, t, t), &mut out).unwrap();
            }
            if let Some(offset) = offset {
                let cold = demux(&out[offset..]);
                let first = cold
                    .iter()
                    .find(|f| matches!(f.frame, MediaFrame::Video { .. }))
                    .unwrap();
                assert_eq!(picture(first).operating_point().htid_plus1(), 1);
            }
            let frames = demux(&out);
            let pics = frames
                .iter()
                .filter(|f| matches!(f.frame, MediaFrame::Video { .. }))
                .map(picture)
                .collect::<Vec<_>>();
            assert_eq!(pics.len(), aus.len());
            if join == Some(1) {
                assert_eq!(pics[1].operating_point().htid_plus1(), 1);
            } else {
                assert!(
                    pics[1]
                        .units()
                        .iter()
                        .all(|(n, _)| n.header().nal_unit_type != VvcNaluType::OpiNut)
                );
            }
            assert!(pics.iter().all(|u| u.operating_point().highest_tid() == 0));
        }
    }
}

#[test]
fn temporal_ols_survives_aud_insertion_without_a_repeated_opi() {
    let units = vtm_ols0();
    let point = units[0].operating_point();
    assert_eq!(point.ols_index(), 0);
    for layout in [None, Some(plan(&[(BASE, 0, 0), (MID, 1, 2), (TOP, 3, 4)]))] {
        let mut mux = MpegTsMuxPlan::try_new(config(), layout).unwrap().muxer();
        let mut out = BytesMut::new();
        let mut asm = VvcAccessUnitAssembler::default().with_operating_point(point);
        for (i, au) in units.iter().enumerate() {
            for (n, ()) in au.units() {
                if n.header().nal_unit_type != VvcNaluType::OpiNut
                    && (i == 0 || n.header().nal_unit_type != VvcNaluType::AudNut)
                {
                    assert!(asm.push(n.clone(), ()).unwrap().is_none());
                }
            }
            let pic = asm.finish_access_unit().unwrap().unwrap();
            let t = i as u64 * 3000;
            mux.push_frame(&video(&pic, t, t), &mut out).unwrap();
        }
        let frames = demux(&out);
        assert_eq!(frames.len(), units.len() + 1);
        for (i, frame) in frames[1..].iter().enumerate() {
            let pic = picture(frame);
            assert_eq!(pic.operating_point(), point);
            assert_eq!(pic.units()[0].0.header().nal_unit_type, VvcNaluType::AudNut);
            assert_eq!(
                pic.units()
                    .iter()
                    .any(|(n, _)| n.header().nal_unit_type == VvcNaluType::OpiNut),
                i == 0
            );
        }
    }
}

#[test]
fn a_later_cra_does_not_replace_the_first_aus_partial_opi() {
    use codec_vvc::VvcNalUnit;
    // OLS absent, Htid 3, with and without future extension bits.
    for payload in [0x62, 0x67] {
        let opi = VvcNalUnit::decode_exact(&[0, 0x61, payload][..]).unwrap();
        let mut asm = VvcAccessUnitAssembler::default();
        let mut mux =
            MpegTsMuxer::new_with_vvc_temporal_plan(config(), plan(&[(BASE, 0, 3)])).unwrap();
        let mut out = BytesMut::new();
        let mut count = 0;
        let mut cut = None;
        for (i, unit) in access_units(CRA).into_iter().take(17).enumerate() {
            if unit.temporal_id() > 3 {
                continue;
            }
            let mut nals = unit.into_nals();
            if i == 0 {
                let start = usize::from(nals[0].header().nal_unit_type == VvcNaluType::AudNut);
                nals.insert(start, opi.clone());
            }
            for n in nals {
                assert!(asm.push(n, ()).unwrap().is_none());
            }
            let pic = asm.finish_access_unit().unwrap().unwrap();
            let t = (i as u64) * 3000;
            assert_eq!(pic.operating_point().highest_tid(), 3);
            if i == 16 {
                mux.mark_segment_boundary();
                cut = Some(out.len());
            }
            mux.push_frame(&video(&pic, t, t), &mut out).unwrap();
            count += 1;
        }
        let cold = demux(&out[cut.unwrap()..]);
        let first = picture(cold.last().unwrap());
        assert_eq!(first.operating_point().highest_tid(), 3);
        assert!(first.units().iter().any(|(n, _)| n == &opi));
        let frames = demux(&out);
        let pictures = frames
            .iter()
            .filter(|f| matches!(f.frame, MediaFrame::Video { .. }))
            .map(picture)
            .collect::<Vec<_>>();
        assert_eq!(pictures.len(), count);
        assert_eq!(
            pictures.last().unwrap().random_access(),
            codec_vvc::VvcRandomAccess::Cra
        );
        for au in pictures {
            assert_eq!(au.operating_point().highest_tid(), 3);
            assert!(
                au.units()
                    .iter()
                    .all(|(n, ())| n.header().nal_unit_type != VvcNaluType::OpiNut || n == &opi)
            );
        }
    }
}

#[test]
fn nal_hrd_binds_the_first_au_to_the_emitted_annex_b_bytes() {
    check_nal_hrd_egress(0, false);
}

#[test]
fn nal_hrd_preserves_the_bp_when_an_aud_precedes_the_next_pt() {
    check_nal_hrd_egress(1, false);
}

#[test]
fn nal_hrd_counts_repeated_parameter_sets_across_a_segment_boundary() {
    check_nal_hrd_egress(1, true);
}

#[test]
fn vtm_nal_hrd_rate_and_cpb_are_checked_before_delivery() {
    check_hrd(MpegTsMuxer::new(config()).unwrap());
    check_hrd(MpegTsMuxer::new_with_vvc_temporal_plan(config(), plan(&[(BASE, 0, 0)])).unwrap());
}

fn set_vtm_hrd(nals: &mut [codec_vvc::VvcNalUnit], schedule: &[u8]) {
    use codec_vvc::VvcNalUnit;
    use wire_codec::ebsp::{rbsp_vec_to_ebsp_bytes, unescape_ebsp_to_rbsp};
    // VTM SPS timing-present flag at NAL bit 895. Fixed 30 Hz,
    // NAL only, one AU schedule, rate/size scales 3 and 4.
    let mut rbsp = unescape_ebsp_to_rbsp(nals[1].payload()).into_owned();
    assert_eq!(rbsp.split_off(109), [0x88, 0x10]);
    rbsp.push(0x89);
    rbsp.extend(1_u32.to_be_bytes());
    rbsp.extend(30_u32.to_be_bytes());
    rbsp.extend_from_slice(schedule);
    nals[1] = VvcNalUnit::try_new(nals[1].header(), rbsp_vec_to_ebsp_bytes(rbsp)).unwrap();
}

fn check_hrd(mut mux: MpegTsMuxer) {
    let units = access_units(VTM);
    let with_hrd = |schedule: &[u8]| {
        let mut nals = units[0].clone().into_nals();
        set_vtm_hrd(&mut nals, schedule);
        VvcAccessUnit::try_new(None, nals)
    };
    let mut out = BytesMut::new();
    // 32 768 × 512 bits/s exceeds the active Main 10 level 3.1.
    let too_fast = with_hrd(&[0x83, 0x4e, 0, 2, 0, 0, 0, 0x20, 0, 0x10]);
    assert!(matches!(
        too_fast,
        Err(codec_vvc::VvcCodecError::InvalidPicture {
            reason: "NAL HRD BitRate exceeds BrNalFactor * MaxBR"
        })
    ));
    // A signalled rate of 64 bit/s cannot carry even the mandatory
    // PCR packets. low_delay_hrd_flag does not alter that rate.
    let slow = with_hrd(&[0x80, 0x09, 0xc2]).unwrap();
    assert!(matches!(
        mux.push_frame(&announce(&slow), &mut out),
        Err(MpegTsAdapterError::UnsupportedVvc { pid: BASE, .. })
    ));
    // A 256-bit CPB cannot hold the first picture.
    let too_small = with_hrd(&[0x83, 0x4e, 0, 0x20, 2, 0x10]).unwrap();
    assert!(matches!(
        mux.push_frame(&video(&too_small, 0, 0), &mut out),
        Err(MpegTsAdapterError::UnsupportedVvc {
            pid: BASE,
            reason: "VVC elementary stream buffer would overflow"
        })
    ));
    assert!(out.is_empty());
    // 2 048 × 512 bits/s, 4 096 × 256 bits. No PTL-rate fallback.
    let valid = with_hrd(&[0x83, 0x4e, 0, 0x20, 0, 0, 0x20, 0, 0x10]).unwrap();
    mux.push_frame(&video(&valid, 0, 0), &mut out).unwrap();
    assert_eq!(check_clock(&out, 1_048_576, 2_700_000), 1);
    let end = packets(&out)
        .last()
        .unwrap()
        .adaptation_field
        .unwrap()
        .pcr
        .unwrap();
    assert_eq!(
        end.ticks_27mhz(),
        ORIGIN * 300 - (513_u64 * 8 * 27_000_000).div_ceil(1_048_576)
    );
    assert_eq!(picture(&demux(&out)[1]), &valid);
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
    let error = mux.push_frame(&other, &mut out).unwrap_err();
    assert!(matches!(
        error,
        MpegTsAdapterError::UnsupportedVideoCodec(_)
    ));
    assert_eq!(
        mux.video_rejection(&other, &error),
        Some(mpegts_adapter::VideoRejection::TemporalPlan)
    );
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
    // Only the PMT declaration differs. PES packets, continuity counters
    // and both PCR anchors are identical for the same representation.
    assert_eq!(&out[2 * TS_PACKET_LEN..], &default_out[2 * TS_PACKET_LEN..]);
    assert_eq!(check_clock(&default_out, VVENC_RATE, 2_700_000), 1);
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

    // The initial OPI may be narrower or wider than the external selection.
    // Neither is a late declaration that may be narrowed for a cold join.
    let key = &access_units(B)[0];
    for (payload, tid) in [(0xf1, 5), (0x52, 0)] {
        let opi = VvcNalUnit::decode_exact(&[0, 0x61, payload][..]).unwrap();
        let mut assembler = VvcAccessUnitAssembler::default()
            .with_operating_point(VvcOperatingPoint::try_new(0, tid).unwrap());
        for nal in std::iter::once(opi).chain(key.clone().into_nals()) {
            assert!(assembler.push(nal, ()).unwrap().is_none());
        }
        let au = assembler.finish().unwrap().unwrap();
        assert_eq!(au.operating_point().highest_tid(), tid);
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
}

#[test]
fn audio_only_pmt_change_defers_repetition_until_a_temporal_zero_picture() {
    check_audio_refresh(MpegTsMuxer::new(config()).unwrap());
    check_audio_refresh(
        MpegTsMuxer::new_with_vvc_temporal_plan(config(), plan(&[(BASE, 0, 0), (TOP, 1, 4)]))
            .unwrap(),
    );
}

fn check_audio_refresh(mut mux: MpegTsMuxer) {
    let units = access_units(CRA);
    let mut out = BytesMut::new();
    mux.push_frame(&video(&units[0], 0, 0), &mut out).unwrap();
    let first = pmt(&out);
    let offset = out.len();
    mux.push_frame(&audio_config(), &mut out).unwrap();
    assert_eq!(out.len(), offset);
    for (i, unit) in units[1..16].iter().enumerate() {
        let t = (i as u64 + 1) * 3_000;
        mux.push_frame(&video(unit, t, t), &mut out).unwrap();
    }
    let second = pmt(&out[offset..]);
    assert_eq!(second.version_number, first.version_number + 1);
    let (audio, video_streams) = second.streams.split_last().unwrap();
    assert_eq!(video_streams, &first.streams);
    assert_eq!(audio.elementary_pid, config().audio_pid);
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
    let audio = audio_config();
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

fn wrapping_mux(layout: Option<VvcTemporalPlan>) -> MpegTsMuxer {
    MpegTsMuxPlan::try_new(
        MpegTsMuxConfig {
            base_timestamp_ticks: ORIGIN,
            ..Default::default()
        },
        layout,
    )
    .unwrap()
    .muxer()
}

#[test]
fn level_one_all_intra_fits_its_transport_rate_without_losing_a_picture() {
    let units = access_units(ALL_INTRA);
    assert_eq!(units.len(), 12);
    for layout in [None, Some(plan(&[(BASE, 0, 0)]))] {
        let mut mux = wrapping_mux(layout);
        let mut out = BytesMut::new();
        for i in 0..36 {
            let ticks = i as u64 * 3750;
            mux.push_frame(&video(&units[i % 12], ticks, ticks), &mut out)
                .unwrap();
        }
        assert_eq!(check_clock(&out, VVENC_RATE, 1_080_000), 36);
        let shared = packets(&out).filter(|p| {
            p.pid.get() == BASE
                && !p.payload_unit_start_indicator
                && !p.payload.is_empty()
                && p.adaptation_field.as_ref().is_some_and(|a| a.pcr.is_some())
        });
        assert!(shared.count() > 0);
        let frames = demux(&out);
        let pictures = frames
            .iter()
            .filter(|f| matches!(f.frame, MediaFrame::Video { .. }));
        assert_eq!(pictures.clone().count(), 36);
        for (i, f) in pictures.enumerate() {
            assert_eq!(f.dts_ticks_rel, i as u64 * 3750);
            assert_delivered_picture(picture(f), &units[i % 12]);
        }
    }
}

// An AU that already contains its own AUD can acquire repeated parameter
// sets between the AUD and the VCL. Compare the actual picture and every
// parameter set it uses, ignoring inactive APSs from earlier pictures.
fn assert_delivered_picture(on_wire: &VvcAccessUnit, source: &VvcAccessUnit) {
    assert!(on_wire.config().same_base_sets(source.config()));
    assert!(
        source
            .config()
            .aps()
            .iter()
            .filter(|set| source.references_aps(set))
            .all(|set| on_wire.config().aps().contains(set))
    );
    let vcl = |(n, _): &&(codec_vvc::VvcNalUnit, ())| n.header().nal_unit_type.is_vcl();
    assert!(
        on_wire
            .units()
            .iter()
            .filter(vcl)
            .eq(source.units().iter().filter(vcl))
    );
}

#[test]
fn returning_to_level_one_keeps_the_preceding_transport_window() {
    use codec_vvc::VvcNalUnit;
    for (source, tid) in [(ALL_INTRA, 0), (B, 5)] {
        let level1 = &access_units(source)[0];
        let mut nals = level1.clone().into_nals();
        let sps = nals
            .iter_mut()
            .find(|n| n.header().nal_unit_type == VvcNaluType::SpsNut)
            .unwrap();
        let mut rbsp = sps.payload().to_vec();
        assert_eq!(rbsp[3], 16);
        rbsp[3] = 32;
        *sps = VvcNalUnit::try_new(sps.header(), rbsp.into()).unwrap();
        let level2 = VvcAccessUnit::try_new(None, nals).unwrap();
        for layout in [None, Some(plan(&[(BASE, 0, tid)]))] {
            for gap in [3750, 4000, 4500] {
                let mut mux = wrapping_mux(layout.clone());
                let mut out = BytesMut::new();
                for (i, unit) in [level1, &level2, level1].into_iter().enumerate() {
                    let ticks = i as u64 * gap;
                    mux.push_frame(&announce(unit), &mut out).unwrap();
                    mux.push_frame(&video(unit, ticks, ticks), &mut out)
                        .unwrap();
                }
                // Even charging every byte at the lower of the two rates
                // must fit for these three small pictures.
                assert_eq!(check_clock(&out, VVENC_RATE, 1_080_000), 3);
                let frames = demux(&out);
                let delivered = frames
                    .iter()
                    .filter(|f| matches!(f.frame, MediaFrame::Video { .. }));
                assert_eq!(delivered.clone().count(), 3);
                for (frame, unit) in delivered.zip([level1, &level2, level1]) {
                    assert!(picture(frame).units().ends_with(unit.units()));
                }
            }
        }
    }
}

#[test]
fn aac_and_vvc_meet_their_deadlines_after_streaming_demux_and_recording() {
    // At 48 kHz each AAC frame spans 1920 ticks. When carried in a
    // different PID, a following VVC AUD can arrive several PESs later.
    for (sample, rate, step) in [
        (VTM, VTM_RATE, 3000),
        (HDR, 1_500 * 1_100, 3000),
        (B, VVENC_RATE, 3000),
        (ALL_INTRA, VVENC_RATE, 3750),
    ] {
        let units = access_units(sample);
        let max_tid = units[0].config().sequence().prefix.sps_max_sublayers_minus1;
        let temporal = if max_tid == 0 {
            plan(&[(BASE, 0, 0)])
        } else {
            plan(&[(BASE, 0, 0), (TOP, 1, max_tid)])
        };
        for layout in [None, Some(temporal)] {
            for (ahead, offset) in [(0, 0), (step, 0), (step, 92_160)] {
                let mut mux = wrapping_mux(layout.clone());
                let mut out = BytesMut::new();
                mux.push_frame(&audio_config(), &mut out).unwrap();
                let mut next_audio = 0;
                for i in 0..36 {
                    let dts = offset + i as u64 * step;
                    while next_audio < dts + ahead {
                        mux.push_frame(&aac(next_audio), &mut out).unwrap();
                        next_audio += 1920;
                    }
                    if i == 0 {
                        mux.push_frame(&announce(&units[0]), &mut out).unwrap();
                    }
                    let pts = if sample == B {
                        offset + ((i / 12) as u64 * 12 + POC[i % 12] + 8) * 3000
                    } else {
                        dts
                    };
                    mux.push_frame(&video(&units[i % units.len()], pts, dts), &mut out)
                        .unwrap();
                }
                while next_audio < offset + 36 * step {
                    mux.push_frame(&aac(next_audio), &mut out).unwrap();
                    next_audio += 1920;
                }
                assert_eq!(check_clock(&out, rate, 2_700_000), 36);
                let received = demux(&out);
                let mut recording = MpegTsMuxer::new(Default::default()).unwrap();
                let mut raw = BytesMut::new();
                for f in &received {
                    let mut next = BytesMut::new();
                    recording.push_frame(&f.frame, &mut next).unwrap();
                    raw.extend_from_slice(&next);
                }
                assert_eq!(check_clock(&raw, rate, 2_700_000), 36);
                for frames in [&received, &demux(&raw)] {
                    let audio = frames
                        .iter()
                        .filter(|f| matches!(f.frame, MediaFrame::Audio { .. }));
                    assert_eq!(
                        audio.clone().count(),
                        (offset + 36 * step).div_ceil(1920) as usize
                    );
                    for (n, f) in audio.enumerate() {
                        assert_eq!(f.pts_ticks_rel, n as u64 * 1920);
                    }
                    let pictures = frames
                        .iter()
                        .filter(|f| matches!(f.frame, MediaFrame::Video { .. }));
                    assert_eq!(pictures.clone().count(), 36);
                    for (i, f) in pictures.enumerate() {
                        assert_eq!(f.dts_ticks_rel, offset + i as u64 * step);
                        assert_delivered_picture(picture(f), &units[i % units.len()]);
                    }
                }
            }
        }
    }
}

// One x264 constrained-baseline 32x32 IDR, without the unregistered SEI.
fn avc_idr(ticks: u64) -> MediaFrame {
    use codec_h264::nalu::NalUnit;
    let timestamp = ticks_to_ns_u64(i128::from(ticks)).unwrap();
    let sps: &[u8] = &[
        0x67, 0x42, 0xc0, 0x0a, 0xda, 0x25, 0xb0, 0x11, 0, 0, 3, 0, 1, 0, 0, 3, 0, 0x32, 0x8f,
        0x12, 0x26, 0xa0,
    ];
    let pps: &[u8] = &[0x68, 0xce, 0x0f, 0xc8];
    let idr: &[u8] = &[
        0x65, 0x88, 0x84, 0x3a, 0x11, 0x8a, 0, 2, 0x31, 0x71, 0xc0, 0, 0x43, 0xca, 0x38, 0, 8, 5,
        0xc9, 0xd7, 0x5e,
    ];
    MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AVC,
            FrameType::KeyFrame,
            MediaFrameTimestamp::new(timestamp, timestamp),
        ),
        payload: VideoFrameUnit::H264 {
            nal_units: [sps, pps, idr]
                .into_iter()
                .map(|n| NalUnit::decode_exact(n).unwrap())
                .collect(),
        },
    }
}

#[test]
fn vvc_avc_switches_bridge_the_actual_clock_on_the_shared_pid() {
    let key = &access_units(B)[0];
    for origin in [0, ORIGIN] {
        for gap in [7200, 9000] {
            let cfg = MpegTsMuxConfig {
                base_timestamp_ticks: origin,
                ..Default::default()
            };
            let mut mux = MpegTsMuxer::new(cfg).unwrap();
            let mut raw = BytesMut::new();
            let mut cc = None;
            let mut last = None;
            for n in 0..5 {
                let ticks = n * gap;
                let mut part = BytesMut::new();
                if n % 2 == 0 {
                    mux.push_frame(&video(key, ticks, ticks), &mut part)
                        .unwrap();
                } else {
                    let idr = avc_idr(ticks);
                    mux.push_frame(&idr, &mut part).unwrap();
                    let mut bare = BytesMut::new();
                    MpegTsMuxer::new(cfg)
                        .unwrap()
                        .push_frame(&idr, &mut bare)
                        .unwrap();
                    let data = |bytes: &[u8]| {
                        packets(bytes)
                            .filter(|p| p.pid == cfg.video_pid && !p.payload.is_empty())
                            .map(|p| (p.adaptation_field, p.payload))
                            .collect::<Vec<_>>()
                    };
                    assert_eq!(data(&part), data(&bare));
                }
                assert_eq!(pmt(&part).pcr_pid, cfg.video_pid);
                for packet in packets(&part).filter(|p| p.pid == cfg.video_pid) {
                    if let Some(before) = cc.replace(packet.continuity_counter) {
                        assert_eq!(
                            packet.continuity_counter,
                            (before + u8::from(!packet.payload.is_empty())) & 15
                        );
                    }
                    if let Some(af) = packet.adaptation_field {
                        assert!(!af.discontinuity_indicator);
                        if let Some(clock) = af.pcr {
                            let now = clock.ticks_27mhz();
                            if let Some(prior) = last.replace(now) {
                                let wrap = (1_u64 << 33) * 300;
                                assert!((1..=2_700_000).contains(&((now + wrap - prior) % wrap)));
                            }
                        }
                    }
                }
                raw.extend_from_slice(&part);
            }
            assert_eq!(
                packets(&raw)
                    .filter(|p| p.pid == cfg.video_pid && p.payload_unit_start_indicator)
                    .count(),
                5
            );
        }
    }
}

#[test]
fn an_announced_video_does_not_take_the_audio_clock_until_a_picture_commits() {
    let key = &access_units(B)[0];
    for layout in [None, Some(plan(&[(BASE, 0, 0), (TOP, 1, 5)]))] {
        let mut mux = MpegTsMuxPlan::try_new(MpegTsMuxConfig::default(), layout)
            .unwrap()
            .muxer();
        let mut out = BytesMut::new();
        mux.push_frame(&audio_config(), &mut out).unwrap();
        mux.push_frame(&announce(key), &mut out).unwrap();
        for n in 0..20 {
            mux.push_frame(&aac(1920 * n), &mut out).unwrap();
        }
        let first = pmt(&out);
        assert_eq!(first.pcr_pid, config().audio_pid);
        assert!(
            packets(&out)
                .filter(|p| p.adaptation_field.as_ref().is_some_and(|a| a.pcr.is_some()))
                .count()
                >= 10
        );
        let saved = out.clone();
        assert!(mux.push_frame(&video(key, 0, 0), &mut out).is_err());
        assert_eq!(out, saved);
        let next = out.len();
        mux.push_frame(&aac(38_400), &mut out).unwrap();
        assert!(
            packets(&out[next..]).any(|p| p.pid == config().audio_pid
                && p.adaptation_field.is_some_and(|a| a.pcr.is_some()))
        );
        let next = out.len();
        mux.push_frame(&video(key, 38_400, 38_400), &mut out)
            .unwrap();
        let second = pmt(&out[next..]);
        assert_eq!(second.pcr_pid, config().video_pid);
        assert_eq!(second.version_number, (first.version_number + 1) & 31);
        assert_eq!(check_clock(&out, VVENC_RATE, 2_700_000), 1);
        let received = demux(&out);
        assert_eq!(
            received
                .iter()
                .filter(|f| matches!(f.frame, MediaFrame::Audio { .. }))
                .count(),
            21
        );
        assert_delivered_picture(picture(received.last().unwrap()), key);
    }
}

#[test]
fn stalled_video_keeps_the_base_clock_and_recovers_without_shifting_audio() {
    let key = &access_units(B)[0];
    for layout in [None, Some(plan(&[(BASE, 0, 0), (TOP, 1, 5)]))] {
        let mut mux = wrapping_mux(layout);
        let mut out = BytesMut::new();
        mux.push_frame(&video(key, 0, 0), &mut out).unwrap();
        mux.push_frame(&audio_config(), &mut out).unwrap();
        for n in 0..50 {
            mux.push_frame(&aac(n * 1920), &mut out).unwrap();
        }
        assert_eq!(check_clock(&out, VVENC_RATE, 1_080_000), 1);
        let before = out.len();
        mux.mark_segment_boundary();
        mux.push_frame(&video(key, 92_160, 92_160), &mut out)
            .unwrap();
        assert_eq!(pmt(&out[before..]).pcr_pid, config().video_pid);
        assert_eq!(check_clock(&out, VVENC_RATE, 1_080_000), 2);
        let frames = demux(&out);
        let audio = frames
            .iter()
            .filter(|f| matches!(f.frame, MediaFrame::Audio { .. }));
        assert_eq!(audio.clone().count(), 50);
        for (n, f) in audio.enumerate() {
            assert_eq!(f.pts_ticks_rel, n as u64 * 1920);
        }
    }
}

#[test]
fn an_impossible_audio_burst_or_expired_pts_rolls_back_the_whole_push() {
    let units = access_units(VTM);
    let run = |reject: bool| {
        let mut mux = MpegTsMuxer::new(MpegTsMuxConfig {
            base_timestamp_ticks: ORIGIN,
            ..Default::default()
        })
        .unwrap();
        let mut out = BytesMut::new();
        // The clock has already been handed to the sink before audio appears.
        mux.push_frame(&video(&units[0], 90_000, 90_000), &mut out)
            .unwrap();
        mux.push_frame(&audio_config(), &mut out).unwrap();
        if reject {
            let mut burst = aac(90_000);
            if let MediaFrame::Audio { payload, .. } = &mut burst {
                *payload = Bytes::from(vec![0; 980]);
            }
            for impossible in [aac(0), burst] {
                let prior = out.clone();
                let error = mux.push_frame(&impossible, &mut out).unwrap_err();
                assert!(matches!(
                    error,
                    MpegTsAdapterError::UnsupportedVvc { pid: BASE, .. }
                ));
                assert_eq!(mux.video_rejection(&impossible, &error), None);
                assert_eq!(out, prior);
            }
        }
        mux.push_frame(&aac(90_000), &mut out).unwrap();
        assert_eq!(check_clock(&out, VTM_RATE, 1_080_000), 1);
        mux.push_frame(&video(&units[1], 93_000, 93_000), &mut out)
            .unwrap();
        assert_eq!(check_clock(&out, VTM_RATE, 1_080_000), 2);
        out
    };
    assert_eq!(run(true), run(false));
}

#[test]
fn multi_packet_audio_does_not_force_a_low_rate_picture_out_of_its_window() {
    // Transport-only stress. Vary the size of the opaque AAC payload to
    // require two or three TS packets. A full GOP can pass even when a
    // spare PCR packet per picture would overflow TB in a later GOP.
    for (sample, rate, step, interval, size) in [
        (B, VVENC_RATE, 3000, 24, 520),
        (ALL_INTRA, VVENC_RATE, 3750, 40, 520),
        (VTM, VTM_RATE, 3000, 100, 340),
    ] {
        let units = access_units(sample);
        for ahead in [0, step] {
            let mut mux = MpegTsMuxer::new(MpegTsMuxConfig {
                pcr_interval_ns: interval * 1_000_000,
                base_timestamp_ticks: ORIGIN,
                ..Default::default()
            })
            .unwrap();
            let mut out = BytesMut::new();
            mux.push_frame(&audio_config(), &mut out).unwrap();
            let mut next_audio = 0;
            for i in 0..60 {
                let ticks = i as u64 * step;
                while next_audio < ticks + ahead {
                    let mut audio = aac(next_audio);
                    if let MediaFrame::Audio { payload, .. } = &mut audio {
                        *payload = Bytes::from(vec![0; size]);
                    }
                    mux.push_frame(&audio, &mut out).unwrap();
                    next_audio += 1920;
                }
                let pts = if sample == B {
                    ((i / 12) as u64 * 12 + POC[i % 12] + 8) * step
                } else {
                    ticks
                };
                mux.push_frame(&video(&units[i % units.len()], pts, ticks), &mut out)
                    .unwrap();
            }
            assert_eq!(check_clock(&out, rate, 2_700_000), 60);
        }
    }
}

#[test]
fn an_inline_pcr_tail_still_meets_dts_during_a_slow_video_handoff() {
    let units = access_units(ALL_INTRA);
    for gap in [7200, 9000, 18_000] {
        let mut mux = MpegTsMuxer::new(MpegTsMuxConfig {
            base_timestamp_ticks: ORIGIN,
            ..Default::default()
        })
        .unwrap();
        let mut raw = BytesMut::new();
        mux.push_frame(&video(&units[0], 0, 0), &mut raw).unwrap();
        mux.push_frame(&video(&units[1], 3750, 3750), &mut raw)
            .unwrap();
        let last = packets(&raw).last().unwrap();
        assert!(!last.payload.is_empty() && last.adaptation_field.unwrap().pcr.is_some());
        let before = raw.len();
        mux.push_frame(&avc_idr(3750 + gap), &mut raw).unwrap();
        let until_avc = packets(&raw[before..])
            .position(|p| p.pid.get() == BASE && p.payload_unit_start_indicator)
            .unwrap();
        assert_eq!(
            check_clock(&raw[..before + until_avc * 188], VVENC_RATE, 1_080_000),
            2
        );
    }
}
