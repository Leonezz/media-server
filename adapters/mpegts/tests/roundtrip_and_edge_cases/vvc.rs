use std::{
    io::Write,
    process::{Command, Stdio},
};

use codec_vvc::{VvcAccessUnit, VvcAccessUnitAssembler, VvcAnnexB, VvcCodecError, VvcNaluType};
use mpegts_adapter::{
    DEFAULT_PMT_PID, DEFAULT_VIDEO_PID, DemuxTraceEvent, DemuxedFrame, MpegTsAdapterResult,
    PacketSliceRef, PsiEvent, StreamCodec, sub_slices_in_payload, ticks_to_ns_u64,
};
use mpegts_formats::{
    PesHeader, Pid, PmtSection, PmtStream, Timestamp33, packetize_bytes, stream_id, stream_type,
};
use yams_diagnostics::{Diagnostic, DiagnosticReport, find_source};

use super::*;

#[path = "temporal.rs"]
mod temporal;

// VTM 24.0, 128 x 96, 10-bit, three pictures. Independent reference bytes
// are shared with Analyzer. The offsets are the three original AUDs.
const VTM: &[u8] = include_bytes!("../../../../analyzer/inputs/tests/vtm.vvc");
const SECOND: usize = 364;
const THIRD: usize = 462;
const BASE: u64 = 126_000;
const PID: u16 = DEFAULT_VIDEO_PID;

fn stream(pid: u16, kind: u8) -> PmtStream {
    PmtStream {
        stream_type: kind,
        elementary_pid: Pid::new(pid).unwrap(),
        descriptors: Vec::new(),
    }
}

fn pmt(pid: u16, version: u8, cc: u8) -> Vec<u8> {
    let es = stream(pid, stream_type::VVC);
    let section = PmtSection::new(1, version, es.elementary_pid, vec![], vec![es]).unwrap();
    wrap_psi_packet(
        Pid::new(DEFAULT_PMT_PID).unwrap(),
        cc,
        &section.encode_to_bytes().unwrap(),
    )
}

fn tables() -> Vec<u8> {
    [encode_pat(DEFAULT_PMT_PID, 0), pmt(PID, 0, 0)].concat()
}

fn pes(pid: u16, cc: &mut u8, pts: Option<u64>, dts: Option<u64>, payload: &[u8]) -> Vec<u8> {
    let header = PesHeader::with_timestamps(
        stream_id::VIDEO_MIN,
        payload.len(),
        pts.map(Timestamp33::new_masked),
        dts.map(Timestamp33::new_masked),
        false,
    )
    .unwrap();
    let mut packet = header.encode_to_bytes().unwrap().to_vec();
    packet.extend_from_slice(payload);
    packetize_bytes(Pid::new(pid).unwrap(), cc, true, None, &packet)
        .unwrap()
        .concat()
}

fn trace(
    raw: &[u8],
    chunk: usize,
    config: MpegTsDemuxConfig,
) -> MpegTsAdapterResult<Vec<DemuxedFrame>> {
    trace_with_pmt(raw, chunk, config, &mut None)
}

struct SingleStreamPmt {
    program: u16,
    pmt_pid: u16,
    es_pid: u16,
    stream_type: u8,
    program_descriptors: usize,
    es_descriptors: usize,
}

fn trace_with_pmt(
    raw: &[u8],
    chunk: usize,
    config: MpegTsDemuxConfig,
    pmt: &mut Option<SingleStreamPmt>,
) -> MpegTsAdapterResult<Vec<DemuxedFrame>> {
    let mut demux = MpegTsStreamDemuxEngine::new(config);
    let mut frames = Vec::new();
    *pmt = None;
    let mut collect = |event: DemuxTraceEvent<'_>| match event {
        DemuxTraceEvent::Frame(df) => frames.push(*df),
        DemuxTraceEvent::Psi(PsiEvent::Pmt { pid, section, .. })
            if section.current_next_indicator =>
        {
            *pmt = match section.streams.as_slice() {
                [es] => Some(SingleStreamPmt {
                    program: section.program_number,
                    pmt_pid: pid.get(),
                    es_pid: es.elementary_pid.get(),
                    stream_type: es.stream_type,
                    program_descriptors: section.program_descriptors.len(),
                    es_descriptors: es.descriptors.len(),
                }),
                _ => None,
            };
        }
        _ => {}
    };
    for data in raw.chunks(chunk) {
        demux.push_bytes_traced(data, &mut collect)?;
    }
    let result = demux.finish_eof_traced(&mut collect);
    // PSI events also include sections outside the selected program.
    if pmt.as_ref().map(|p| p.program) != demux.stream_info().map(|info| info.program_number) {
        *pmt = None;
    }
    result?;
    assert_eq!(demux.total_buffered_bytes(), 0);
    Ok(frames)
}

fn gather(raw: &[u8], slices: &[PacketSliceRef]) -> Vec<u8> {
    slices
        .iter()
        .flat_map(|s| {
            let start = s.packet_seq as usize * TS_PACKET_LEN;
            &raw[start + s.byte_range.start..start + s.byte_range.end]
        })
        .copied()
        .collect()
}

fn unit_of(frame: &MediaFrame) -> &VvcAccessUnit {
    let MediaFrame::Video {
        frame_info,
        payload: VideoFrameUnit::Vvc { unit },
    } = frame
    else {
        panic!("VVC video frame expected")
    };
    assert_eq!(frame_info.codec_id, VideoCodecCommon::VVC);
    assert_eq!(
        frame_info.frame_type == FrameType::KeyFrame,
        unit.can_start_stream()
    );
    unit
}

fn check_source(raw: &[u8], df: &DemuxedFrame, redundant: usize) {
    let logical = unit_of(&df.frame);
    let source = df.vvc_source.as_ref().unwrap();
    assert_eq!(df.payload_slices, df.framed_slices);
    assert_eq!(
        df.pes_header_ref.as_ref(),
        source.pes[0].header_slices.first()
    );
    let physical = gather(raw, &df.framed_slices);
    let annex_b = VvcAnnexB::decode_exact(physical.as_slice()).unwrap();
    assert_eq!(source.nals.len(), annex_b.units().len());
    assert_eq!(source.nals.len(), logical.units().len() + redundant);
    let mut cursor = 0;
    for part in &source.pes {
        assert_eq!(part.au_range.start, cursor);
        assert_eq!(part.au_range.len(), part.pes_range.len());
        assert_eq!(
            PesHeader::decode_exact(gather(raw, &part.header_slices).as_slice()).unwrap(),
            part.header
        );
        cursor = part.au_range.end;
    }
    assert_eq!(cursor, physical.len());
    for (i, (n, u)) in source.nals.iter().zip(annex_b.units()).enumerate() {
        assert_eq!(n.packet, u.packet);
        assert_eq!(n.nal_range, u.nal_range);
        assert_eq!(n.unit_index, i.checked_sub(redundant));
        let slices = sub_slices_in_payload(&df.framed_slices, n.nal_range.clone());
        assert_eq!(gather(raw, &slices), u.nal.encode_to_bytes().unwrap());
        if let Some(index) = n.unit_index {
            assert_eq!(u.nal, logical.units()[index].0);
        }
    }
}

fn vtm_units() -> Vec<VvcAccessUnit> {
    let annex_b = VvcAnnexB::decode_exact(Bytes::from_static(VTM)).unwrap();
    let mut assembler = VvcAccessUnitAssembler::default();
    let mut units = Vec::new();
    for n in annex_b.units() {
        if let Some(au) = assembler.push(n.nal.clone(), ()).unwrap() {
            units.push(au);
        }
    }
    units.extend(assembler.finish().unwrap());
    assert_eq!(units.len(), 3);
    units
}

fn video(unit: VvcAccessUnit, pts: u64, dts: u64) -> MediaFrame {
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
            unit: Box::new(unit),
        },
    }
}

fn mux(frames: impl IntoIterator<Item = MediaFrame>, base_timestamp_ticks: u64) -> Bytes {
    let mut muxer = MpegTsMuxer::new(MpegTsMuxConfig {
        base_timestamp_ticks,
        ..Default::default()
    })
    .expect("YAMS VVC MPEG-TS muxer initialization failed");
    let mut output = BytesMut::new();
    for (index, frame) in frames.into_iter().enumerate() {
        muxer
            .push_frame(&frame, &mut output)
            .unwrap_or_else(|error| {
                panic!(
                    "YAMS VVC MPEG-TS mux failed at frame {index}: {}",
                    transport_report(&error)
                )
            });
    }
    output.freeze()
}

fn video_pes_random_access(raw: &[u8]) -> Vec<bool> {
    let (packets, trailing) = raw.as_chunks::<TS_PACKET_LEN>();
    assert!(trailing.is_empty());
    packets
        .iter()
        .map(|packet| TsPacket::decode_exact(packet.as_slice()).unwrap())
        .filter(|packet| packet.pid.get() == PID && packet.payload_unit_start_indicator)
        .map(|packet| {
            packet
                .adaptation_field
                .is_some_and(|af| af.random_access_indicator)
        })
        .collect()
}

#[test]
fn vtm_roundtrip_keeps_complete_units_and_signed_pts_dts_across_wrap() {
    let units = vtm_units();
    let base = (1 << 33) - 2_000;
    let times = [(0, 0), (4_500, 3_000), (3_000, 6_000)];
    let raw = mux(
        units
            .iter()
            .cloned()
            .zip(times)
            .map(|(u, (p, d))| video(u, p, d)),
        base,
    );
    let frames = trace(
        &raw,
        1,
        MpegTsDemuxConfig {
            strict_eof: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(frames.len(), 4);
    let MediaFrame::VideoConfig { config, .. } = &frames[0].frame else {
        panic!("config expected")
    };
    let VideoConfig::Vvc(cfg) = config.as_ref() else {
        panic!("VVC config expected")
    };
    assert_eq!((cfg.width(), cfg.height()), (128, 96));
    assert!(frames[0].is_synthesized_config && frames[0].vvc_source.is_none());
    for ((df, expected), (pts, dts)) in frames[1..].iter().zip(&units).zip(times) {
        assert_eq!(unit_of(&df.frame), expected);
        assert_eq!(df.pid.get(), PID);
        assert_eq!((df.pts_ticks_rel, df.dts_ticks_rel), (pts, dts));
        let h = &df.vvc_source.as_ref().unwrap().pes[0].header;
        assert_eq!(h.pts.unwrap(), Timestamp33::new_masked(base + pts));
        assert_eq!(
            h.dts.unwrap_or(h.pts.unwrap()),
            Timestamp33::new_masked(base + dts)
        );
        check_source(&raw, df, 0);
    }
    let mut plain = MpegTsStreamDemuxEngine::new(Default::default());
    let mut out = Vec::new();
    plain.push_bytes(&raw, &mut out).unwrap();
    plain.finish_eof(&mut out).unwrap();
    assert_eq!(
        plain.stream_info().unwrap().video_codec,
        Some(VideoCodecCommon::VVC)
    );
    assert_eq!(plain.cc_discontinuities(), 0);
    assert_eq!(out.len(), frames.len());
    for (a, b) in out[1..].iter().zip(&frames[1..]) {
        assert_eq!(unit_of(a), unit_of(&b.frame));
    }
}

#[test]
fn application_nals_survive_ts_while_discarded_headers_cannot_split_the_au() {
    let raw = [
        &VTM[..187],
        &[0, 0, 0, 1, 0, 0xe1, 0x80],
        &[0, 0, 0, 1, 0x40, 0x41, 0x80],
        &VTM[187..306],
        &[0, 0, 1, 0x40, 0xa1, 0x80],
        &[0, 0, 0, 1, 0, 0xf1, 0x80],
        &VTM[306..SECOND],
    ]
    .concat();
    let mut cc = 0;
    let ts = [
        tables(),
        pes(PID, &mut cc, Some(BASE), None, &raw),
        pes(PID, &mut cc, Some(BASE + 3_000), None, &VTM[SECOND..THIRD]),
    ]
    .concat();
    let frames = trace(&ts, 1, MpegTsDemuxConfig::default()).unwrap();
    assert_eq!(frames.len(), 3);
    let first = &frames[1];
    let unit = unit_of(&first.frame);
    assert!(unit.can_start_stream());
    assert_eq!(unit.slices().len(), 1);
    assert_eq!(
        unit.units()[5].0.header().nal_unit_type,
        VvcNaluType::Unspec28
    );
    assert_eq!(
        unit.units()[7].0.header().nal_unit_type,
        VvcNaluType::Unspec30
    );
    let source = first.vvc_source.as_ref().unwrap();
    assert_eq!(source.nals.len(), 11);
    assert_eq!(gather(&ts, &first.framed_slices), raw);
    assert!(source.nals.iter().map(|n| n.unit_index).eq([
        Some(0),
        Some(1),
        Some(2),
        Some(3),
        Some(4),
        Some(5),
        None,
        Some(6),
        None,
        Some(7),
        Some(8),
    ]));
    let output = mux([video(unit.clone(), BASE, BASE)], 0);
    let remuxed = trace(&output, TS_PACKET_LEN, MpegTsDemuxConfig::default()).unwrap();
    assert_eq!(unit_of(&remuxed[1].frame), unit);
}

#[test]
fn every_pes_split_including_aud_header_and_slice_has_exact_packet_lineage() {
    let expected = vtm_units().remove(0);
    for cut in 1..SECOND {
        let mut cc = 0;
        let raw = [
            tables(),
            pes(PID, &mut cc, Some(BASE), Some(BASE - 900), &VTM[..cut]),
            pes(PID, &mut cc, None, None, &VTM[cut..SECOND]),
        ]
        .concat();
        let frames = trace(&raw, 83, Default::default()).unwrap();
        assert_eq!(frames.len(), 2, "cut {cut}");
        let df = &frames[1];
        assert_eq!(unit_of(&df.frame), &expected);
        assert_eq!((df.pts_ticks_rel, df.dts_ticks_rel), (900, 0));
        assert_eq!(gather(&raw, &df.framed_slices), VTM[..SECOND]);
        let parts = &df.vvc_source.as_ref().unwrap().pes;
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].au_range, 0..cut);
        assert_eq!(parts[1].au_range, cut..SECOND);
        assert_eq!(parts[1].header.pts, None);
        check_source(&raw, df, 0);
    }
}

#[test]
fn continuation_pes_timestamp_belongs_to_the_first_au_starting_in_that_pes() {
    let mut cc = 0;
    let cut = SECOND - 20;
    let raw = [
        tables(),
        pes(PID, &mut cc, Some(BASE), None, &VTM[..cut]),
        pes(
            PID,
            &mut cc,
            Some(BASE + 4_500),
            Some(BASE + 3_000),
            &VTM[cut..THIRD],
        ),
        pes(PID, &mut cc, Some(BASE + 6_000), None, &VTM[THIRD..]),
    ]
    .concat();
    let frames = trace(&raw, 23, Default::default()).unwrap();
    assert_eq!(frames.len(), 4);
    let a = &frames[1];
    let b = &frames[2];
    assert_eq!(a.vvc_source.as_ref().unwrap().pes[1].pes_range, 0..20);
    assert_eq!(
        b.vvc_source.as_ref().unwrap().pes[0].pes_range,
        20..THIRD - cut
    );
    assert_eq!((a.pts_ticks_rel, a.dts_ticks_rel), (0, 0));
    assert_eq!((b.pts_ticks_rel, b.dts_ticks_rel), (4_500, 3_000));
    for df in &frames[1..] {
        check_source(&raw, df, 0);
    }
}

#[test]
fn pending_packet_ids_cover_split_headers_and_completed_pes_until_delivery() {
    let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
    let mut out = Vec::new();
    let mut raw = tables();
    let mut cc = 0;
    raw.extend(pes(PID, &mut cc, Some(BASE), None, &VTM[..80]));
    let header =
        PesHeader::with_timestamps(stream_id::VIDEO_MIN, SECOND - 80, None, None, false).unwrap();
    let header = header.encode_to_bytes().unwrap();
    let pid = Pid::new(PID).unwrap();
    let (pkt, taken) = TsPacket::pack_payload(pid, true, cc, None, &header[..4]).unwrap();
    assert_eq!(taken, 4);
    cc += 1;
    raw.extend(pkt.encode_to_bytes().unwrap());
    demux.push_bytes(&raw, &mut out).unwrap();
    let pending = |d: &MpegTsStreamDemuxEngine| d.pending_vvc_packet_seqs().collect::<Vec<_>>();
    assert_eq!(pending(&demux), [2, 3]);
    let rest = [&header[4..], &VTM[80..SECOND]].concat();
    for packet in packetize_bytes(pid, &mut cc, false, None, &rest).unwrap() {
        raw.extend_from_slice(&packet);
        demux.push_bytes(&packet, &mut out).unwrap();
        assert_eq!(pending(&demux), (2..demux.packet_seq()).collect::<Vec<_>>());
    }
    assert!(out.is_empty());
    let first = pending(&demux);
    let mut emitted = Vec::new();
    let latest = pes(PID, &mut cc, Some(BASE + 3000), None, &VTM[SECOND..THIRD]);
    raw.extend_from_slice(&latest);
    demux
        .push_bytes_traced(&latest, |ev| {
            if let DemuxTraceEvent::Frame(df) = ev {
                emitted.push(df)
            }
        })
        .unwrap();
    assert_eq!(emitted.len(), 2);
    assert_eq!(emitted[1].packet_seqs.as_slice(), first);
    let part = &emitted[1].vvc_source.as_ref().unwrap().pes[1];
    assert_eq!(part.header_slices.len(), 2);
    assert_eq!(gather(&raw, &part.header_slices), header);
    check_source(&raw, &emitted[1], 0);
    assert_eq!(pending(&demux), [demux.packet_seq() - 1]);
    demux.finish_eof(&mut out).unwrap();
    assert_eq!(out.len(), 1);
    assert!(pending(&demux).is_empty());
}

#[test]
fn pmt_version_preserves_au_and_cc_but_real_mapping_changes_release_them() {
    let mut cc = 0;
    let before = pes(PID, &mut cc, Some(BASE), None, &VTM[..80]);
    let after = pes(PID, &mut cc, None, None, &VTM[80..SECOND]);
    for version in [0, 1] {
        let raw = [
            tables(),
            before.clone(),
            pmt(PID, version, 1),
            after.clone(),
        ]
        .concat();
        let frames = trace(&raw, 37, Default::default()).unwrap();
        assert_eq!(frames.len(), 2);
        assert!(
            frames
                .iter()
                .all(|df| df.is_vvc() && !df.after_discontinuity)
        );
        check_source(&raw, &frames[1], 0);
    }
    let mut changed = stream(PID, stream_type::VVC);
    changed
        .descriptors
        .push(mpegts_formats::TsDescriptor::decode_exact(&[0x3f, 2, 0x15, 0x7e][..]).unwrap());
    for replacement in [
        encode_pmt(DEFAULT_PMT_PID, vec![changed.clone()], 1),
        pmt(PID + 1, 0, 1),
        encode_pmt(DEFAULT_PMT_PID, vec![stream(PID, stream_type::AVC)], 1),
        encode_pat(DEFAULT_PMT_PID + 1, 1),
    ] {
        let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
        let mut out = Vec::new();
        let prefix = [tables(), before.clone()].concat();
        demux.push_bytes(&prefix, &mut out).unwrap();
        assert_eq!(demux.pending_vvc_packet_seqs().collect::<Vec<_>>(), [2]);
        demux.push_bytes(&replacement, &mut out).unwrap();
        assert_eq!(demux.pending_vvc_packet_seqs().count(), 0);
        assert_eq!(demux.total_buffered_bytes(), 0);
        demux.finish_eof(&mut out).unwrap();
        assert!(out.is_empty());
    }
    let strict = MpegTsDemuxConfig {
        cc_policy: CcDiscontinuityPolicy::Fail,
        ..Default::default()
    };
    let restart = |replacement| {
        [
            tables(),
            before.clone(),
            replacement,
            pes(PID, &mut 12, Some(BASE + 3000), None, &VTM[..SECOND]),
        ]
        .concat()
    };
    assert!(matches!(
        trace(&restart(pmt(PID, 1, 1)), 23, strict),
        Err(MpegTsAdapterError::ContinuityDiscontinuity {
            pid: PID,
            expected: 1,
            actual: 12
        })
    ));
    let raw = restart(encode_pmt(DEFAULT_PMT_PID, vec![changed], 1));
    let recovered = trace(&raw, 23, strict).unwrap();
    assert_eq!(recovered.len(), 2);
    assert!(
        recovered
            .iter()
            .all(|df| df.is_vvc() && df.after_discontinuity)
    );
    assert!(recovered[1].packet_seqs.iter().all(|seq| *seq >= 4));
    check_source(&raw, &recovered[1], 0);
}

#[test]
fn only_a_discontinuous_pcr_on_the_declared_pid_reanchors_the_program_clock() {
    use mpegts_formats::{AdaptationField, Pcr};
    let transport = |restart: u64, explicit: bool, with_pcr: bool, pcr_pid: u16| {
        let section = PmtSection::new(
            1,
            0,
            Pid::new(pcr_pid).unwrap(),
            vec![],
            vec![stream(PID, stream_type::VVC)],
        )
        .unwrap();
        let mut raw = encode_pat(DEFAULT_PMT_PID, 0);
        raw.extend(wrap_psi_packet(
            Pid::new(DEFAULT_PMT_PID).unwrap(),
            0,
            &section.encode_to_bytes().unwrap(),
        ));
        let mut cc = 0;
        for (index, pts) in [540_000, 543_000, restart, restart + 3000]
            .into_iter()
            .enumerate()
        {
            let body = if index % 2 == 0 {
                &VTM[..SECOND]
            } else {
                &VTM[SECOND..THIRD]
            };
            let header = PesHeader::with_timestamps(
                stream_id::VIDEO_MIN,
                body.len(),
                Some(Timestamp33::new_masked(pts)),
                None,
                false,
            )
            .unwrap();
            let mut data = header.encode_to_bytes().unwrap().to_vec();
            data.extend_from_slice(body);
            let change = index == 2;
            if change && !explicit {
                cc = (cc + 1) & 0xf;
            }
            let pcr = (!change || with_pcr).then(|| Pcr::new(pts - 9000, 0).unwrap());
            let af = AdaptationField {
                discontinuity_indicator: change && explicit,
                pcr,
                ..Default::default()
            };
            raw.extend(
                packetize_bytes(Pid::new(PID).unwrap(), &mut cc, true, Some(af), &data)
                    .unwrap()
                    .concat(),
            );
        }
        raw
    };
    for (restart, explicit, offset) in [(BASE, true, 0), (546_000, false, 6000)] {
        let raw = transport(restart, explicit, true, PID);
        let frames = trace(&raw, 73, Default::default()).unwrap();
        let mut after = frames
            .iter()
            .filter(|df| df.vvc_source.is_some())
            .skip_while(|df| !df.after_discontinuity);
        let idr = after.next().unwrap();
        assert!(unit_of(&idr.frame).is_random_access());
        assert_eq!(idr.pts_ticks_rel, offset);
        assert_eq!(
            idr.vvc_source.as_ref().unwrap().pes[0]
                .header
                .pts
                .unwrap()
                .get(),
            restart
        );
        let following = after.next().unwrap();
        assert_eq!(following.pts_ticks_rel, offset + 3000);
        assert!(!following.after_discontinuity);
        assert!(after.next().is_none());
        check_source(&raw, idr, 0);
        check_source(&raw, following, 0);
    }
    for raw in [
        transport(BASE, false, true, PID),
        transport(BASE, true, false, PID),
        transport(BASE, true, true, PID + 1),
    ] {
        assert!(matches!(
            trace(&raw, 97, Default::default()),
            Err(MpegTsAdapterError::TimestampOutOfRange)
        ));
    }
}

#[test]
fn cc_gap_drops_continuations_and_recovers_only_with_fresh_parameter_sets() {
    let mut cc = 0;
    let mut raw = tables();
    let prefix = pes(PID, &mut cc, Some(BASE), None, &VTM[..90]);
    raw.extend_from_slice(&prefix);
    raw.extend_from_slice(&prefix); // exact duplicate
    cc += 1;
    raw.extend(pes(PID, &mut cc, None, None, &VTM[90..SECOND]));
    raw.extend(pes(
        PID,
        &mut cc,
        Some(BASE + 3_000),
        None,
        &VTM[SECOND..THIRD],
    ));
    let start = raw.len() / TS_PACKET_LEN;
    raw.extend(pes(PID, &mut cc, Some(BASE + 6_000), None, &VTM[..SECOND]));
    let recovered = trace(&raw, TS_PACKET_LEN, Default::default()).unwrap();
    assert_eq!(recovered.len(), 2);
    assert!(recovered.iter().all(|df| df.after_discontinuity));
    assert_eq!(recovered[1].packet_seqs[0], start as u64);
    check_source(&raw, &recovered[1], 0);
    let err = trace(
        &raw,
        1,
        MpegTsDemuxConfig {
            cc_policy: CcDiscontinuityPolicy::Fail,
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(matches!(
        err,
        MpegTsAdapterError::ContinuityDiscontinuity {
            pid: PID,
            expected: 1,
            actual: 2
        }
    ));
    let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
    let mut out = Vec::new();
    demux
        .push_bytes(&raw[..TS_PACKET_LEN * 4], &mut out)
        .unwrap();
    assert_eq!(demux.pending_vvc_packet_seqs().collect::<Vec<_>>(), [2]);
    demux.notify_discontinuity(&mut out).unwrap();
    assert!(out.is_empty());
    assert_eq!(demux.pending_vvc_packet_seqs().count(), 0);
    assert_eq!(demux.total_buffered_bytes(), 0);
}

#[test]
fn video_discontinuity_is_consumed_once_without_requesting_a_second_recovery_idr() {
    let mut cc = 0;
    let prefix = [tables(), pes(PID, &mut cc, Some(BASE), None, &VTM[..80])].concat();
    let mut out = Vec::new();
    let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
    demux.push_bytes(&prefix, &mut out).unwrap();
    // A gap on PAT alone did not interrupt the video PID.
    demux
        .push_bytes(&encode_pat(DEFAULT_PMT_PID, 2), &mut out)
        .unwrap();
    assert_eq!(demux.cc_discontinuities(), 1);
    assert!(!demux.take_video_discontinuity());
    assert!(!demux.has_pending_discontinuity());
    demux.notify_discontinuity(&mut out).unwrap();
    assert!(demux.take_video_discontinuity());
    assert!(!demux.take_video_discontinuity());

    let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
    cc += 1; // Video gap followed by a whole IDR and the next AUD in the same batch.
    let raw = [
        prefix,
        pes(PID, &mut cc, Some(BASE + 3000), None, &VTM[..SECOND]),
        pes(PID, &mut cc, Some(BASE + 6000), None, &VTM[SECOND..THIRD]),
    ]
    .concat();
    demux.push_bytes(&raw, &mut out).unwrap();
    assert_eq!(demux.cc_discontinuities(), 1);
    assert_eq!(out.len(), 2);
    assert!(unit_of(&out[1]).is_random_access());
    assert!(!demux.take_video_discontinuity());
    assert!(!demux.has_pending_discontinuity());

    let mut legacy = MpegTsStreamDemuxEngine::new(Default::default());
    let raw = [
        encode_pat(DEFAULT_PMT_PID, 0),
        encode_pmt(DEFAULT_PMT_PID, vec![stream(PID, stream_type::AVC)], 0),
        encode_pat(DEFAULT_PMT_PID, 2),
    ]
    .concat();
    legacy.push_bytes(&raw, &mut out).unwrap();
    assert!(legacy.take_video_discontinuity());
    assert!(!legacy.has_pending_discontinuity());
}

#[test]
fn late_opi_is_resolved_after_pes_and_segment_boundaries_at_true_eof() {
    let d = include_bytes!("../../../../codec/vvc/tests/vvenc-cra.vvc");
    let idr_aud = &[0, 0, 0, 1, 0, 0xa1, 0x88][..];
    let radl_aud = &[0, 0, 0, 1, 0, 0xa2, 0x28][..];
    let low = &[0, 0, 0, 1, 0, 0x61, 0x4a][..];
    let high = &[0, 0, 0, 1, 0, 0x61, 0x6a][..];
    let idr = [idr_aud, &d[..480]].concat();
    let cra = &d[2540..3083];
    let low_cra = [idr_aud, low, cra].concat();
    let radl = [radl_aud, &d[480..761]].concat();
    let mut cc = 0;
    let mut input = tables();
    for (i, au) in [&idr, &low_cra, &idr, &radl].into_iter().enumerate() {
        input.extend(pes(PID, &mut cc, Some(BASE + 3000 * i as u64), None, au));
    }
    for late in [Some(high), None] {
        let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
        let mut frames = Vec::new();
        demux.push_bytes(&input, &mut frames).unwrap();
        demux.finish_segment_traced(|_| {}).unwrap();
        if let Some(opi) = late {
            let end = [idr_aud, opi, cra].concat();
            let mut last_cc = cc;
            demux
                .push_bytes(
                    &pes(PID, &mut last_cc, Some(BASE + 12000), None, &end),
                    &mut frames,
                )
                .unwrap();
        }
        let result = demux.finish_eof(&mut frames);
        assert_eq!(result.is_ok(), late.is_some(), "{result:?}");
        let tids: Vec<_> = frames
            .iter()
            .filter_map(|f| match f {
                MediaFrame::Video {
                    payload: VideoFrameUnit::Vvc { unit },
                    ..
                } => Some(unit.temporal_id()),
                _ => None,
            })
            .collect();
        if late.is_some() {
            assert_eq!(tids, [0, 0, 0, 1, 0]);
        } else {
            assert!(tids.starts_with(&[0, 0, 0]));
        }
    }
}

#[test]
fn continuous_hls_parts_wait_for_an_aud_or_true_eof_and_keep_pes_sources() {
    let strict = MpegTsDemuxConfig {
        cc_policy: CcDiscontinuityPolicy::Fail,
        strict_eof: true,
        ..Default::default()
    };
    // Exercise a part ending in the middle of the suffix SEI and a part
    // ending exactly at the last byte of a picture, without the next AUD.
    for cut in [344, SECOND] {
        let mut demux = MpegTsStreamDemuxEngine::new(strict);
        let mut cc = 0;
        let mut raw = [tables(), pes(PID, &mut cc, Some(BASE), None, &VTM[..cut])].concat();
        let mut out = Vec::new();
        demux.push_bytes(&raw, &mut out).unwrap();
        demux
            .finish_segment_traced(|ev| assert!(!matches!(ev, DemuxTraceEvent::Frame(_))))
            .unwrap();
        assert!(out.is_empty());
        let pending = demux.pending_vvc_packet_seqs().collect::<Vec<_>>();
        assert!(!pending.is_empty());
        let offset = raw.len();
        raw.extend(encode_pat(DEFAULT_PMT_PID, 1));
        raw.extend(pmt(PID, 0, 1));
        if cut < SECOND {
            raw.extend(pes(PID, &mut cc, None, None, &VTM[cut..SECOND]));
        }
        raw.extend(pes(
            PID,
            &mut cc,
            Some(BASE + 3000),
            None,
            &VTM[SECOND..THIRD],
        ));
        let mut frames = Vec::new();
        let collect = |ev: DemuxTraceEvent<'_>| {
            if let DemuxTraceEvent::Frame(df) = ev {
                frames.push(*df);
            }
        };
        demux.push_bytes_traced(&raw[offset..], collect).unwrap();
        demux
            .finish_segment_traced(|ev| assert!(!matches!(ev, DemuxTraceEvent::Frame(_))))
            .unwrap();
        assert_eq!(frames.len(), 2);
        assert!(frames[1].packet_seqs.starts_with(&pending));
        assert_eq!(
            frames[1].vvc_source.as_ref().unwrap().pes.len(),
            1 + usize::from(cut < SECOND)
        );
        assert_eq!(gather(&raw, &frames[1].framed_slices), VTM[..SECOND]);
        assert_eq!(demux.pending_vvc_packet_seqs().count(), 1);
        demux
            .finish_eof_traced(|ev| {
                if let DemuxTraceEvent::Frame(df) = ev {
                    frames.push(*df);
                }
            })
            .unwrap();
        assert_eq!(frames.len(), 3);
        for (i, df) in frames[1..].iter().enumerate() {
            assert_eq!(df.pts_ticks_rel, i as u64 * 3000);
            check_source(&raw, df, 0);
        }
        demux.finish_eof(&mut out).unwrap();
        assert!(out.is_empty());
        assert_eq!(demux.total_buffered_bytes(), 0);
    }
}

#[test]
fn segment_end_commits_only_a_bounded_picture_closed_by_eos_or_eob() {
    for terminal in [0xa9, 0xb1] {
        let body = [&VTM[..SECOND], &[0, 0, 1, 0, terminal]].concat();
        let raw = [tables(), pes(PID, &mut 0, Some(BASE), None, &body)].concat();
        let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
        let mut out = Vec::new();
        for generation in 0..2 {
            if generation != 0 {
                demux.notify_discontinuity(&mut out).unwrap();
            }
            demux.push_bytes(&raw, &mut out).unwrap();
            assert!(out.is_empty());
            let mut frames = Vec::new();
            demux
                .finish_segment_traced(|ev| {
                    if let DemuxTraceEvent::Frame(df) = ev {
                        frames.push(*df);
                    }
                })
                .unwrap();
            assert_eq!(frames.len(), 2);
            assert_eq!(frames[1].after_discontinuity, generation != 0);
            let all = raw.repeat(generation + 1);
            assert_eq!(gather(&all, &frames[1].framed_slices), body);
            check_source(&all, &frames[1], 0);
            assert_eq!(demux.pending_vvc_packet_seqs().count(), 0);
        }
        demux.finish_eof(&mut out).unwrap();
        assert!(out.is_empty());

        let unbounded = [
            tables(),
            encode_video_pes_packets(PID, &mut 0, BASE, None, &body),
        ]
        .concat();
        let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
        demux.push_bytes(&unbounded, &mut out).unwrap();
        demux
            .finish_segment_traced(|ev| assert!(!matches!(ev, DemuxTraceEvent::Frame(_))))
            .unwrap();
        assert!(demux.pending_vvc_packet_seqs().next().is_some());
        demux.finish_eof(&mut out).unwrap();
        assert_eq!(out.len(), 2);
    }
}

#[test]
fn segment_end_waits_for_the_entire_terminal_nal_and_preserves_both_pes() {
    let end = [0, 0, 1, 0, 0xb1];
    for cut in 1..end.len() {
        let mut cc = 0;
        let head = [&VTM[..SECOND], &end[..cut]].concat();
        let mut raw = [tables(), pes(PID, &mut cc, Some(BASE), None, &head)].concat();
        let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
            strict_eof: true,
            ..Default::default()
        });
        let mut out = Vec::new();
        demux.push_bytes(&raw, &mut out).unwrap();
        demux
            .finish_segment_traced(|ev| assert!(!matches!(ev, DemuxTraceEvent::Frame(_))))
            .unwrap();
        let offset = raw.len();
        raw.extend(pes(PID, &mut cc, None, None, &end[cut..]));
        demux.push_bytes(&raw[offset..], &mut out).unwrap();
        assert!(out.is_empty());
        let mut frames = Vec::new();
        demux
            .finish_segment_traced(|ev| {
                if let DemuxTraceEvent::Frame(df) = ev {
                    frames.push(*df);
                }
            })
            .unwrap();
        assert_eq!(frames.len(), 2);
        let video = &frames[1];
        let source = video.vvc_source.as_ref().unwrap();
        assert_eq!(source.pes.len(), 2);
        assert_eq!(source.pes[0].au_range, 0..head.len());
        assert_eq!(source.pes[1].au_range, head.len()..SECOND + end.len());
        assert_eq!(
            source.nals.last().unwrap().packet,
            SECOND..SECOND + end.len()
        );
        check_source(&raw, video, 0);
        assert_eq!(demux.pending_vvc_packet_seqs().count(), 0);
    }
}

#[test]
fn timeline_end_commits_terminal_unbounded_pes_before_reset_with_old_packet_sources() {
    let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
    let mut raw = Vec::new();
    let mut out = Vec::new();
    for pts in [540_000, BASE] {
        let start = raw.len();
        let body = [&VTM[..SECOND], &[0, 0, 1, 0, 0xb1]].concat();
        raw.extend(tables());
        raw.extend(encode_video_pes_packets(PID, &mut 0, pts, None, &body));
        demux.push_bytes(&raw[start..], &mut out).unwrap();
        demux
            .finish_segment_traced(|ev| assert!(!matches!(ev, DemuxTraceEvent::Frame(_))))
            .unwrap();
        let pending = demux.pending_vvc_packet_seqs().collect::<Vec<_>>();
        let mut frames = Vec::new();
        demux
            .finish_timeline_traced(|ev| {
                if let DemuxTraceEvent::Frame(df) = ev {
                    frames.push(*df);
                }
            })
            .unwrap();
        assert_eq!(frames.len(), 2);
        let video = &frames[1];
        assert_eq!(video.pts_ticks_rel, 0);
        assert_eq!(video.packet_seqs.as_slice(), pending);
        assert_eq!(
            video.vvc_source.as_ref().unwrap().pes[0]
                .header
                .pts
                .unwrap()
                .get(),
            pts
        );
        assert_eq!(gather(&raw, &video.framed_slices), body);
        check_source(&raw, video, 0);
        assert!(demux.pending_vvc_packet_seqs().next().is_none());
        demux
            .finish_timeline_traced(|ev| assert!(!matches!(ev, DemuxTraceEvent::Frame(_))))
            .unwrap();
        demux.reset_timeline();
    }
    // A damaged suffix is not an implicit signal that the picture ended.
    let partial = [
        tables(),
        encode_video_pes_packets(PID, &mut 0, BASE, None, &VTM[..344]),
    ]
    .concat();
    demux.push_bytes(&partial, &mut out).unwrap();
    demux
        .finish_timeline_traced(|ev| assert!(!matches!(ev, DemuxTraceEvent::Frame(_))))
        .unwrap();
    demux.reset_timeline();
    demux.finish_eof(&mut out).unwrap();
    assert!(out.is_empty());
    assert!(demux.pending_vvc_packet_seqs().next().is_none());
}

#[test]
fn timeline_end_delivers_only_the_delimited_prefix_of_a_mixed_unbounded_pes() {
    let raw = [
        tables(),
        encode_video_pes_packets(PID, &mut 0, BASE, None, &VTM[..SECOND + 11]),
    ]
    .concat();
    let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
    let mut out = Vec::new();
    demux.push_bytes(&raw, &mut out).unwrap();
    assert!(out.is_empty());
    let mut frames = Vec::new();
    demux
        .finish_timeline_traced(|ev| {
            if let DemuxTraceEvent::Frame(df) = ev {
                frames.push(*df);
            }
        })
        .unwrap();
    assert_eq!(frames.len(), 2);
    assert_eq!(gather(&raw, &frames[1].framed_slices), VTM[..SECOND]);
    let source = frames[1].vvc_source.as_ref().unwrap();
    assert_eq!(source.pes[0].pes_range, 0..SECOND);
    check_source(&raw, &frames[1], 0);
    assert!(demux.pending_vvc_packet_seqs().next().is_some());
    demux.reset_timeline();
    assert!(demux.pending_vvc_packet_seqs().next().is_none());
    demux.finish_eof(&mut out).unwrap();
    assert!(out.is_empty());
}

#[test]
fn segment_or_pmt_update_inside_a_vvc_pes_preserves_continuations() {
    for bounded in [true, false] {
        let mut cc = 0;
        let body = if bounded {
            pes(PID, &mut cc, Some(BASE), None, &VTM[..SECOND])
        } else {
            encode_video_pes_packets(PID, &mut cc, BASE, None, &VTM[..SECOND])
        };
        let mut raw = tables();
        raw.extend(&body[..TS_PACKET_LEN]);
        let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
            strict_eof: true,
            cc_policy: CcDiscontinuityPolicy::Fail,
            ..Default::default()
        });
        let mut out = Vec::new();
        demux.push_bytes(&raw, &mut out).unwrap();
        demux
            .finish_segment_traced(|ev| assert!(!matches!(ev, DemuxTraceEvent::Frame(_))))
            .unwrap();
        assert!(out.is_empty());
        assert!(demux.pending_vvc_packet_seqs().eq([2]));
        let offset = raw.len();
        raw.extend(encode_pat(DEFAULT_PMT_PID, 1));
        raw.extend(pmt(PID, 1, 1));
        raw.extend(&body[TS_PACKET_LEN..]);
        demux.push_bytes(&raw[offset..], &mut out).unwrap();
        assert!(out.is_empty());
        let mut frames = Vec::new();
        demux
            .finish_eof_traced(|ev| {
                if let DemuxTraceEvent::Frame(df) = ev {
                    frames.push(*df);
                }
            })
            .unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[1].packet_seqs.as_slice(), [2, 5, 6]);
        assert_eq!(frames[1].vvc_source.as_ref().unwrap().pes.len(), 1);
        assert_eq!(unit_of(&frames[1].frame), &vtm_units()[0]);
        check_source(&raw, &frames[1], 0);
    }
}

#[test]
fn cc_recovery_skips_old_tail_before_first_timed_aud_even_with_split_prefix() {
    let tail = &VTM[344..SECOND];
    for first in [1, 2, 3, 4, 5, 6, SECOND] {
        let mut cc = 0;
        let mut raw = tables();
        raw.extend(pes(PID, &mut cc, Some(BASE), None, &VTM[..90]));
        cc += 1;
        let start = [tail, &VTM[..first]].concat();
        raw.extend(pes(PID, &mut cc, Some(BASE + 3000), None, &start));
        if first < SECOND {
            raw.extend(pes(PID, &mut cc, None, None, &VTM[first..SECOND]));
        }
        raw.extend(pes(
            PID,
            &mut cc,
            Some(BASE + 6000),
            None,
            &VTM[SECOND..THIRD],
        ));
        let frames = trace(&raw, 53, Default::default()).unwrap();
        assert_eq!(frames.len(), 3);
        let idr = &frames[1];
        assert!(idr.after_discontinuity);
        assert_eq!(unit_of(&idr.frame), &vtm_units()[0]);
        assert_eq!(gather(&raw, &idr.framed_slices), VTM[..SECOND]);
        let part = &idr.vvc_source.as_ref().unwrap().pes[0];
        assert_eq!(part.header.pts.unwrap().get(), BASE + 3000);
        assert_eq!(part.pes_range, tail.len()..start.len());
        assert_eq!(part.au_range, 0..first);
        assert_eq!(frames[2].pts_ticks_rel - idr.pts_ticks_rel, 3000);
        assert!(!frames[2].after_discontinuity);
        check_source(&raw, idr, 0);
        check_source(&raw, &frames[2], 0);
        let strict = MpegTsDemuxConfig {
            cc_policy: CcDiscontinuityPolicy::Fail,
            ..Default::default()
        };
        assert!(matches!(
            trace(&raw, 97, strict),
            Err(MpegTsAdapterError::ContinuityDiscontinuity { pid: PID, .. })
        ));
    }
}

#[test]
fn aud_lookahead_is_charged_to_its_own_au_and_rechecked_at_eof() {
    let exact = MpegTsDemuxConfig {
        max_pes_bytes: SECOND,
        max_pes_packets: 3,
        ..Default::default()
    };
    for cut in 1..=5 {
        let mut cc = 0;
        let mut raw = [
            tables(),
            pes(PID, &mut cc, Some(BASE), None, &VTM[..SECOND]),
        ]
        .concat();
        raw.extend(pes(
            PID,
            &mut cc,
            Some(BASE + 3000),
            None,
            &VTM[SECOND..SECOND + cut],
        ));
        let mut demux = MpegTsStreamDemuxEngine::new(exact);
        let mut out = Vec::new();
        demux.push_bytes(&raw, &mut out).unwrap();
        assert!(out.is_empty());
        assert_eq!(demux.pending_vvc_packet_seqs().count(), 4);
        assert!(matches!(
            demux.finish_eof(&mut out),
            Err(MpegTsAdapterError::PesByteBudgetExceeded { pid: PID, .. })
        ));
        assert!(out.is_empty());
        assert_eq!(demux.pending_vvc_packet_seqs().count(), 0);
        raw.extend(pes(PID, &mut cc, None, None, &VTM[SECOND + cut..THIRD]));
        let frames = trace(&raw, 71, exact).unwrap();
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[1].packet_seqs.as_slice(), [2, 3, 4]);
        assert_eq!(frames[2].packet_seqs.as_slice(), [5, 6]);
        assert_eq!(frames[2].pts_ticks_rel, 3000);
        check_source(&raw, &frames[1], 0);
        check_source(&raw, &frames[2], 0);
    }
}

#[test]
fn aggregate_budget_applies_to_a_picture_even_with_many_short_bounded_pes() {
    let mut raw = tables();
    let mut cc = 0;
    for (i, chunk) in VTM[..SECOND].chunks(100).enumerate() {
        raw.extend(pes(PID, &mut cc, (i == 0).then_some(BASE), None, chunk));
    }
    for config in [
        MpegTsDemuxConfig {
            max_pes_bytes: SECOND - 1,
            ..Default::default()
        },
        MpegTsDemuxConfig {
            max_pes_packets: 3,
            ..Default::default()
        },
        MpegTsDemuxConfig {
            max_total_buffered_bytes: 3 * TS_PACKET_LEN,
            ..Default::default()
        },
    ] {
        let err = trace(&raw, raw.len(), config).unwrap_err();
        assert!(
            matches!(
                err,
                MpegTsAdapterError::PesByteBudgetExceeded {
                    pid: PID,
                    bytes: SECOND,
                    ..
                } | MpegTsAdapterError::PesPacketBudgetExceeded {
                    pid: PID,
                    packets: 4,
                    ..
                } | MpegTsAdapterError::TotalBufferBudgetExceeded { .. }
            ),
            "{err:?}"
        );
    }
    let exact = MpegTsDemuxConfig {
        max_pes_bytes: SECOND,
        max_pes_packets: 4,
        ..Default::default()
    };
    raw.extend(pes(
        PID,
        &mut cc,
        Some(BASE + 3000),
        None,
        &VTM[SECOND..THIRD],
    ));
    let result = trace(&raw, 33, exact).unwrap();
    assert_eq!(result.len(), 3);
    check_source(&raw, &result[1], 0);
}

#[test]
fn unsupported_programs_and_invalid_or_untimed_access_units_are_not_delivered() {
    let base = stream(PID, stream_type::VVC);
    let subset = stream(PID + 1, stream_type::VVC_TEMPORAL_SUBSET);
    assert_eq!(StreamCodec::from_pmt_stream(&base), Some(StreamCodec::Vvc));
    assert_eq!(StreamCodec::from_pmt_stream(&subset), None);
    for streams in [
        vec![subset.clone()],
        vec![stream(Pid::NULL.get(), stream_type::VVC)],
        vec![stream(Pid::PAT.get(), stream_type::VVC)],
        vec![stream(DEFAULT_PMT_PID, stream_type::VVC)],
        vec![
            base.clone(),
            subset,
            stream(PID + 2, stream_type::VVC_TEMPORAL_SUBSET),
        ],
        vec![base.clone(), stream(PID + 1, stream_type::VVC)],
        vec![base.clone(), stream(PID, stream_type::AAC_ADTS)],
        vec![base, stream(PID + 1, stream_type::HEVC)],
    ] {
        let raw = [
            encode_pat(DEFAULT_PMT_PID, 0),
            encode_pmt(DEFAULT_PMT_PID, streams, 0),
        ]
        .concat();
        assert!(matches!(
            trace(&raw, 1, Default::default()),
            Err(MpegTsAdapterError::UnsupportedVvc { .. })
        ));
    }
    let mut invalid = VTM[..SECOND].to_vec();
    invalid[4] |= 0x80;
    let mut conflict = VTM[..144].to_vec();
    conflict[6] = 0xa8; // extra generic AUD
    conflict[14] ^= 1; // change the repeated SPS
    conflict.extend_from_slice(&VTM[..SECOND]);
    for (p, body) in [
        (Some(BASE), &VTM[7..SECOND]), // missing AUD
        (Some(BASE), &VTM[..144]),     // no picture
        (Some(BASE), &VTM[..5]),       // truncated NAL header
        (Some(BASE), &invalid),
        (Some(BASE), &conflict),
        (None, &VTM[..SECOND]),
    ] {
        let raw = [tables(), pes(PID, &mut 0, p, None, body)].concat();
        let mut plain = MpegTsStreamDemuxEngine::new(Default::default());
        let mut out = Vec::new();
        let err = plain
            .push_bytes(&raw, &mut out)
            .and_then(|_| plain.finish_eof(&mut out))
            .unwrap_err();
        assert!(out.is_empty());
        let traced = trace(&raw, 17, Default::default()).unwrap_err();
        assert_eq!(err.to_string(), traced.to_string());
        assert!(matches!(
            err,
            MpegTsAdapterError::UnsupportedVvc { .. }
                | MpegTsAdapterError::DecodeVideoAccessUnit(_)
        ));
    }
    // A single PES timestamp cannot be reused for a second picture.
    let raw = [tables(), pes(PID, &mut 0, Some(BASE), None, &VTM[..THIRD])].concat();
    let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
    let mut out = Vec::new();
    demux.push_bytes(&raw, &mut out).unwrap();
    assert!(matches!(
        demux.finish_eof(&mut out),
        Err(MpegTsAdapterError::UnsupportedVvc { .. })
    ));
    assert_eq!(out.len(), 2);
}

#[test]
fn mux_adds_missing_aud_and_active_sets_and_rolls_back_mismatched_codec() {
    let first = vtm_units().remove(0);
    let config = first.config().clone();
    let bare = first
        .clone()
        .into_nals()
        .into_iter()
        .filter(|n| {
            let kind = n.header().nal_unit_type;
            kind != VvcNaluType::AudNut && !kind.is_parameter_set()
        })
        .collect();
    let bare = VvcAccessUnit::try_new(Some(config.clone()), bare).unwrap();
    let announcement = MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::from(config)),
        layer_id: None,
    };
    let mut muxer = MpegTsMuxer::new(Default::default()).unwrap();
    let mut output = BytesMut::from(&b"prefix"[..]);
    muxer.push_frame(&announcement, &mut output).unwrap();
    let mut invalid = video(bare.clone(), 0, 0);
    if let MediaFrame::Video { frame_info, .. } = &mut invalid {
        frame_info.codec_id = VideoCodecCommon::HEVC;
    }
    assert!(muxer.push_frame(&invalid, &mut output).is_err());
    assert_eq!(&output[..], b"prefix");
    muxer
        .push_frame(&video(bare.clone(), 0, 0), &mut output)
        .unwrap();
    let raw = output.split_off(b"prefix".len()).freeze();
    assert_eq!(raw, mux([announcement, video(bare, 0, 0)], 0));
    let decoded = trace(&raw, 1, Default::default()).unwrap();
    assert_eq!(decoded.len(), 2);
    let restored = unit_of(&decoded[1].frame);
    assert_eq!(restored.config(), first.config());
    assert_eq!(restored.units()[0].0, first.make_aud().unwrap());
    // A detached config stores APS by (type, ID), independently of wire order.
    let sets: Vec<_> = restored
        .units()
        .iter()
        .filter(|(n, ())| n.header().nal_unit_type.is_parameter_set())
        .map(|(n, ())| n)
        .collect();
    let cfg = first.config();
    assert_eq!(
        sets,
        [cfg.sps(), cfg.pps()]
            .into_iter()
            .chain(cfg.aps())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        restored.units()[1 + sets.len()..],
        first.units()[1 + sets.len()..]
    );
    check_source(&raw, &decoded[1], 0);
}

#[test]
fn redundant_transport_prefix_retains_every_physical_nal_even_when_split_across_pes() {
    let mut generic = VTM[..144].to_vec();
    generic[6] = 0xa8;
    let mut cc = 0;
    let raw = [
        tables(),
        pes(PID, &mut cc, Some(BASE), None, &generic[..60]),
        pes(
            PID,
            &mut cc,
            None,
            None,
            &[&generic[60..], &VTM[..SECOND]].concat(),
        ),
    ]
    .concat();
    let frames = trace(&raw, 1, Default::default()).unwrap();
    assert_eq!(frames.len(), 2);
    check_source(&raw, &frames[1], 3);
    assert_eq!(unit_of(&frames[1].frame), &vtm_units()[0]);
    let ranges = &frames[1].vvc_source.as_ref().unwrap().nals;
    assert!(
        sub_slices_in_payload(&frames[1].framed_slices, ranges[1].nal_range.clone()).len() >= 2
    );
    assert_ne!(ranges[1].nal_range, ranges[4].nal_range);
}

#[test]
fn pmt_video_descriptor_matches_stream_dci_without_requiring_every_sps_to_repeat_its_level() {
    use mpegts_formats::TsDescriptor;

    // Single PTL in DCI, profile 1, main tier, frame-only constraint, level 4.
    // The 10-bit VTM sequence itself signals the lower level 3.1.
    let dci = [0, 0, 0, 1, 0, 0x69, 0, 2, 64, 0x80, 0, 0x40];
    let body = [&VTM[..7], &dci, &VTM[7..SECOND]].concat();
    let input = |level| {
        let video = [0x39, 6, 0x02, 0, 0xb0, level, 0x1f, 0xb1];
        let mut declaration = stream(PID, stream_type::VVC);
        declaration.descriptors = vec![
            TsDescriptor::decode_exact(video.as_slice()).unwrap(),
            TsDescriptor::decode_exact(&[0x3f, 2, 0x15, 0x7e][..]).unwrap(),
        ];
        [
            encode_pat(DEFAULT_PMT_PID, 0),
            encode_pmt(DEFAULT_PMT_PID, vec![declaration], 0),
            pes(PID, &mut 0, Some(BASE), None, &body),
        ]
        .concat()
    };
    let raw = input(64);
    let frames = trace(&raw, 91, Default::default()).unwrap();
    assert_eq!(frames.len(), 2);
    check_source(&raw, &frames[1], 0);
    let err = trace(&input(51), 91, Default::default()).unwrap_err();
    assert!(matches!(
        err,
        MpegTsAdapterError::UnsupportedVvc { pid: PID, .. }
    ));
}

fn timed_vtm_picture(scale: u32, schedules: &[u8]) -> Vec<u8> {
    use wire_codec::ebsp::{rbsp_vec_to_ebsp_bytes, unescape_ebsp_to_rbsp};

    // The VTM SPS timing-present flag is NAL bit 895.
    let annex = VvcAnnexB::decode_exact(&VTM[..SECOND]).unwrap();
    let sps = &annex.units()[1];
    let mut rbsp = unescape_ebsp_to_rbsp(sps.nal.payload()).into_owned();
    assert_eq!(rbsp.split_off(109), [0x88, 0x10]);
    rbsp.push(0x89);
    rbsp.extend(1001u32.to_be_bytes());
    rbsp.extend(scale.to_be_bytes());
    rbsp.extend_from_slice(schedules);
    let start = sps.nal_range.start + codec_vvc::VvcNaluHeader::LEN;
    [
        &VTM[..start],
        &rbsp_vec_to_ebsp_bytes(rbsp),
        &VTM[sps.nal_range.end..SECOND],
    ]
    .concat()
}

#[test]
fn pmt_timing_matches_the_active_sps_or_vps_tick_and_exact_clock_ratio() {
    use mpegts_formats::{
        TsDescriptor, VvcClock, VvcClockRatio, VvcTimingAndHrdDescriptor, VvcTimingInfo,
    };
    use std::num::NonZeroU32;

    // Fixed-rate, no-CPB syntax from codec-vvc's timing-only reference vector.
    let picture = |scale| timed_vtm_picture(scale, &[0x31]);
    let transport = |clock, tick, body: &[u8]| {
        let mut es = stream(PID, stream_type::VVC);
        es.descriptors
            .push(TsDescriptor::VvcTimingAndHrd(VvcTimingAndHrdDescriptor {
                hrd_management_valid_flag: false,
                picture_and_timing_info: Some(VvcTimingInfo {
                    clock,
                    num_units_in_tick: NonZeroU32::new(tick).unwrap(),
                }),
            }));
        [
            encode_pat(DEFAULT_PMT_PID, 0),
            encode_pmt(DEFAULT_PMT_PID, vec![es], 0),
            pes(PID, &mut 0, Some(BASE), None, body),
        ]
        .concat()
    };
    let ratio = |n, k| {
        VvcClock::Explicit(VvcClockRatio {
            n: NonZeroU32::new(n).unwrap(),
            k: NonZeroU32::new(k).unwrap(),
        })
    };
    let body = picture(30_000);
    for (clock, tick, valid) in [
        (ratio(1, 900), 1001, true),
        (ratio(2, 1800), 1001, true),
        (ratio(1, 900), 1002, false),
        (ratio(1, 300), 1001, false),
        (ratio(u32::MAX, u32::MAX), 1001, false),
        (VvcClock::Khz90, 1001, false),
    ] {
        let raw = transport(clock, tick, &body);
        let result = trace(&raw, 71, Default::default());
        if valid {
            let frames = result.unwrap();
            assert_eq!(frames.len(), 2);
            check_source(&raw, &frames[1], 0);
        } else {
            assert!(matches!(
                result,
                Err(MpegTsAdapterError::UnsupportedVvc { pid: PID, .. })
            ));
        }
    }
    // A VPS clock covers every OLS (§7.4.6.1), including this base
    // picture whose SPS does not repeat it. Keep VTM's AUD and base PU,
    // select OLS 0 in the OPI and add the codec's OLS 1 HRD schedule.
    use wire_codec::ebsp::{rbsp_vec_to_ebsp_bytes, unescape_ebsp_to_rbsp};
    let data = include_bytes!("../../../../codec/vvc/tests/vtm-grouped.vvc");
    let annex = VvcAnnexB::decode_exact(&data[..]).unwrap();
    let vps = &annex.units()[2];
    let mut rbsp = unescape_ebsp_to_rbsp(vps.nal.payload()).into_owned();
    assert_eq!(rbsp.split_off(19), [0x56, 0x40]);
    rbsp.push(0x57);
    rbsp.extend(1u32.to_be_bytes());
    rbsp.extend(25u32.to_be_bytes());
    rbsp.extend([0xd0, 0, 0x12, 0xfe, 0x43, 0xce, 0x40]);
    let coded = [
        &data[..13],
        &[0xe5],
        &data[15..vps.nal_range.start + codec_vvc::VvcNaluHeader::LEN],
        &rbsp_vec_to_ebsp_bytes(rbsp),
        &data[vps.nal_range.end..328],
    ]
    .concat();
    for (scale, tick) in [(25, 1), (25, 2), (30, 1)] {
        let raw = transport(ratio(scale, 27_000_000), tick, &coded);
        let result = trace(&raw, 41, Default::default());
        if (scale, tick) == (25, 1) {
            assert_eq!(result.unwrap().len(), 2);
        } else {
            assert!(
                matches!(result,Err(MpegTsAdapterError::UnsupportedVvc {pid:PID, reason}) if reason.contains("PMT VVC")),
                "{scale}/{tick}: {:?}",
                result.as_ref().map(Vec::len)
            );
        }
    }
    // Absence of timing in both parameter sets is not contrary evidence.
    for body in [&VTM[..SECOND], &picture(90_000)] {
        let raw = transport(VvcClock::Khz90, 1001, body);
        assert_eq!(trace(&raw, 41, Default::default()).unwrap().len(), 2);
    }
}

#[test]
fn same_id_sps_replacement_requires_matching_mux_configuration_and_precedes_the_picture() {
    let mut changed = VTM[..SECOND].to_vec();
    // SPS general_level_idc of this vector, from level 3.1 to 4.
    assert_eq!(changed[16], 51);
    changed[16] = 64;
    let mut cc = 0;
    let raw = [
        tables(),
        pes(PID, &mut cc, Some(BASE), None, &VTM[..SECOND]),
        pes(PID, &mut cc, Some(BASE + 3000), None, &changed),
    ]
    .concat();
    let frames = trace(&raw, 7, Default::default()).unwrap();
    assert_eq!(frames.len(), 4);
    for (pair, level) in frames.as_chunks::<2>().0.iter().zip([51, 64]) {
        let MediaFrame::VideoConfig { config, .. } = &pair[0].frame else {
            panic!("configuration expected")
        };
        let VideoConfig::Vvc(cfg) = config.as_ref() else {
            panic!("VVC expected")
        };
        assert_eq!(cfg.as_ref(), unit_of(&pair[1].frame).config());
        assert_eq!(
            cfg.sequence()
                .prefix
                .profile_tier_level
                .as_ref()
                .unwrap()
                .general_level_idc,
            level
        );
        check_source(&raw, &pair[1], 0);
    }
    let mut muxer = MpegTsMuxer::new(Default::default()).unwrap();
    let mut output = BytesMut::new();
    for df in &frames[..2] {
        muxer.push_frame(&df.frame, &mut output).unwrap();
    }
    let before = output.clone();
    assert!(matches!(
        muxer.push_frame(&frames[3].frame, &mut output),
        Err(MpegTsAdapterError::UnsupportedVvc { .. })
    ));
    assert_eq!(output, before);
    for df in &frames[2..] {
        muxer.push_frame(&df.frame, &mut output).unwrap();
    }
    assert_eq!(output, mux(frames.into_iter().map(|df| df.frame), 0));
    let again = trace(&output, 191, Default::default()).unwrap();
    assert_eq!(again.len(), 4);
    assert_eq!(gather(&output, &again[3].framed_slices), changed);
}

fn tid1_prefix_aps_units() -> [VvcAccessUnit; 2] {
    use codec_vvc::{VvcNalUnit, VvcNaluHeader, VvcTemporalIdPlus1};
    use wire_codec::{BitRead, BitWrite, MsbBitWriter, RbspBitReader};

    let units = vtm_units();
    let mut idr = units[0].clone().into_nals();
    // NAL bit positions from FFmpeg trace_headers on the VTM SPS. Raise
    // sps_max_sublayers_minus1 to 1, omit a separate sublayer level and
    // share the original DPB parameters between both temporal sublayers.
    let mut original = RbspBitReader::new(idr[1].payload());
    let mut sps = MsbBitWriter::new();
    for bit in 16..899 {
        match bit {
            56 => sps.write_bits(8, 0).unwrap(), // sublayer level flag + padding
            111 => sps.write_bit(false),         // sps_sublayer_dpb_params_flag
            _ => (),
        }
        let value = original.read_bit().unwrap();
        sps.write_bit(bit == 26 || value);
    }
    assert!(original.read_bit().unwrap()); // rbsp_stop_one_bit
    sps.write_rbsp_trailing_bits();
    idr[1] = VvcNalUnit::try_new(idr[1].header(), sps.into_ebsp_bytes()).unwrap();
    let tid1 = |nal: &VvcNalUnit| {
        let header = VvcNaluHeader {
            nuh_temporal_id_plus1: VvcTemporalIdPlus1::TID1,
            ..nal.header()
        };
        VvcNalUnit::try_new(header, nal.payload().clone()).unwrap()
    };
    let aps = tid1(&idr[3]);
    let first = VvcAccessUnit::try_new(None, idr).unwrap();
    let mut trail: Vec<_> = units[1].units().iter().map(|(n, ())| tid1(n)).collect();
    trail.insert(1, aps.clone());
    let second = VvcAccessUnit::try_new(Some(first.config().clone()), trail).unwrap();
    assert!(first.config().same_base_sets(second.config()));
    assert!(!first.config().aps().contains(&aps));
    assert!(second.references_aps(&aps));
    [first, second]
}

#[test]
fn tid1_prefix_aps_update_does_not_reinsert_tid0_parameter_sets() {
    let [first, second] = tid1_prefix_aps_units();
    let raw = mux(
        [
            video(first.clone(), 0, 0),
            video(second.clone(), 3000, 3000),
        ],
        BASE,
    );
    let frames = trace(&raw, 37, Default::default()).unwrap();
    assert_eq!(frames.len(), 4);
    assert_eq!(unit_of(&frames[3].frame), &second);
    check_source(&raw, &frames[3], 0);
    assert_eq!(mux(frames.iter().map(|df| df.frame.clone()), BASE), raw);

    // A detached configuration still needs exactly the new prefix in-band.
    let mut trail = second.clone().into_nals();
    trail.remove(1);
    let bare = VvcAccessUnit::try_new(Some(second.config().clone()), trail).unwrap();
    for announce in [false, true] {
        let mut input = vec![video(first.clone(), 0, 0)];
        if announce {
            input.push(frames[2].frame.clone());
        }
        input.push(video(bare.clone(), 3000, 3000));
        assert_eq!(mux(input, BASE), raw);
    }

    // Starting a segment still requires the base sets. They cannot be
    // inserted into a TID1 AU, and a failed attempt must not write bytes.
    let mut muxer = MpegTsMuxer::new(Default::default()).unwrap();
    let mut out = BytesMut::new();
    muxer.push_frame(&video(first, 0, 0), &mut out).unwrap();
    muxer.mark_segment_boundary();
    let before = out.clone();
    muxer.push_frame(&frames[2].frame, &mut out).unwrap();
    assert!(matches!(
        muxer.push_frame(&video(second, 3000, 3000), &mut out),
        Err(MpegTsAdapterError::EncodeVideoAccessUnit(_))
    ));
    assert_eq!(out, before);
}

#[test]
fn suffix_aps_is_inherited_after_its_picture_for_direct_mux_and_demux_remux() {
    use codec_vvc::{VvcNalUnit, VvcNaluHeader};

    let units = vtm_units();
    let mut nals = units[0].clone().into_nals();
    let suffix = VvcNalUnit::try_new(
        VvcNaluHeader::new(VvcNaluType::SuffixApsNut),
        nals[3].payload().clone(),
    )
    .unwrap();
    nals.push(suffix.clone());
    let first = VvcAccessUnit::try_new(None, nals).unwrap();
    let after = first.config_after_picture().unwrap();
    assert_ne!(first.config(), &after);
    assert!(after.aps().contains(&suffix));
    let second = VvcAccessUnit::try_new(Some(after.clone()), units[1].clone().into_nals()).unwrap();
    let raw = mux(
        [
            video(first.clone(), 0, 0),
            video(second.clone(), 3000, 3000),
        ],
        BASE,
    );
    let frames = trace(&raw, 61, Default::default()).unwrap();
    assert_eq!(frames.len(), 4);
    for (pair, expected) in frames.as_chunks::<2>().0.iter().zip([&first, &second]) {
        let MediaFrame::VideoConfig { config, .. } = &pair[0].frame else {
            panic!("expected active configuration")
        };
        let VideoConfig::Vvc(config) = config.as_ref() else {
            panic!("expected VVC")
        };
        assert_eq!(config.as_ref(), expected.config());
        assert_eq!(unit_of(&pair[1].frame), expected);
        check_source(&raw, &pair[1], 0);
    }
    let remuxed = mux(frames.iter().map(|df| df.frame.clone()), BASE);
    assert_eq!(remuxed, raw);
    // The config alone cannot move a suffix APS before the first picture
    // on a fresh output. Reject it without exposing partial bytes.
    let mut fresh = MpegTsMuxer::new(Default::default()).unwrap();
    let mut output = BytesMut::new();
    fresh.push_frame(&frames[2].frame, &mut output).unwrap();
    assert!(matches!(
        fresh.push_frame(&frames[3].frame, &mut output),
        Err(MpegTsAdapterError::UnsupportedVvc { .. })
    ));
    assert!(output.is_empty());

    // This is a structural IDR, but the LMCS prefix has been removed.
    // Only a receiver that saw the preceding suffix can use the picture.
    let mut idr = units[0].clone().into_nals();
    idr.remove(3);
    let dependent = VvcAccessUnit::try_new(Some(after), idr).unwrap();
    assert!(dependent.is_random_access());
    assert_eq!(dependent.required_suffix_aps().next(), Some(&suffix));
    let mut hinted_idr = video(dependent.clone(), 3000, 3000);
    if let MediaFrame::Video { frame_info, .. } = &mut hinted_idr {
        frame_info.frame_type = FrameType::KeyFrame;
    }
    let raw = mux([video(first, 0, 0), hinted_idr], BASE);
    assert_eq!(video_pes_random_access(&raw), [true, false]);
    let frames = trace(&raw, 41, Default::default()).unwrap();
    assert_eq!(unit_of(&frames.last().unwrap().frame), &dependent);
    assert_eq!(mux(frames.into_iter().map(|df| df.frame), BASE), raw);
}

#[test]
fn unused_suffix_aps_allows_idr_entry_without_becoming_available_on_the_new_output() {
    use codec_vvc::{VvcNalUnit, VvcNaluHeader};

    let units = vtm_units();
    let mut nals = units[0].clone().into_nals();
    let mut lmcs = nals[3].payload().to_vec();
    assert_eq!(lmcs[0], 0x20);
    lmcs[0] = 0x21; // Same LMCS parameters, APS id 1 instead of 0.
    let suffix =
        VvcNalUnit::try_new(VvcNaluHeader::new(VvcNaluType::SuffixApsNut), lmcs.into()).unwrap();
    nals.push(suffix.clone());
    let first = VvcAccessUnit::try_new(None, nals).unwrap();
    let history = first.config_after_picture().unwrap();
    let idr = VvcAccessUnit::try_new(Some(history.clone()), units[0].clone().into_nals()).unwrap();
    assert!(idr.config().aps().contains(&suffix));
    assert_eq!(idr.picture_header().ph_lmcs_aps_id, Some(0));

    // FFmpeg trace_headers locates the two-bit ph_lmcs_aps_id at NAL bit
    // 31. Its low bit is bit 16 of the payload, after the two-byte header.
    let mut follow = units[1].clone().into_nals();
    let mut slice = follow[1].payload().to_vec();
    slice[2] |= 0x80;
    follow[1] = VvcNalUnit::try_new(follow[1].header(), slice.into()).unwrap();
    let dependent = VvcAccessUnit::try_new(Some(history.clone()), follow).unwrap();
    assert_eq!(dependent.picture_header().ph_lmcs_aps_id, Some(1));
    let requires_id1 = video(dependent.clone(), 3000, 3000);

    for with_aud in [true, false] {
        let mut fresh = MpegTsMuxer::new(Default::default()).unwrap();
        let mut raw = BytesMut::new();
        let entry = if with_aud {
            idr.clone()
        } else {
            fresh
                .push_frame(
                    &MediaFrame::VideoConfig {
                        timestamp_nano: 0,
                        config: Box::new(VideoConfig::from(history.clone())),
                        layer_id: None,
                    },
                    &mut raw,
                )
                .unwrap();
            let mut nals = idr.clone().into_nals();
            nals.remove(0);
            VvcAccessUnit::try_new(Some(history.clone()), nals).unwrap()
        };
        fresh.push_frame(&video(entry, 0, 0), &mut raw).unwrap();
        let frames = trace(&raw, 61, Default::default()).unwrap();
        assert_eq!(unit_of(&frames[1].frame), &units[0]);
        assert_eq!(gather(&raw, &frames[1].framed_slices), VTM[..SECOND]);
        let before = raw.clone();
        assert!(matches!(
            fresh.push_frame(&requires_id1, &mut raw),
            Err(MpegTsAdapterError::UnsupportedVvc { .. })
        ));
        assert_eq!(raw, before);
    }

    // On a continuous output the original suffix really was delivered.
    let raw = mux(
        [
            video(first, 0, 0),
            video(idr, 3000, 3000),
            video(dependent.clone(), 6000, 6000),
        ],
        BASE,
    );
    let frames = trace(&raw, 97, Default::default()).unwrap();
    assert_eq!(unit_of(&frames.last().unwrap().frame), &dependent);
    assert_eq!(video_pes_random_access(&raw), [true, true, false]);
}

#[test]
fn ordinary_vvc_clock_yields_to_avc_and_resumes_on_the_same_pid() {
    let mut muxer = MpegTsMuxer::new(MpegTsMuxConfig {
        base_timestamp_ticks: BASE,
        ..Default::default()
    })
    .unwrap();
    let idr = &vtm_units()[0];
    let mut out = BytesMut::new();
    muxer
        .push_frame(&video(idr.clone(), 0, 0), &mut out)
        .unwrap();
    let avc = || [h264_config(0).0, h264_video(30_000_000, 30_000_000, true)];
    let from = out.len();
    for frame in avc() {
        muxer.push_frame(&frame, &mut out).unwrap();
    }
    let payloads = |bytes: &[u8]| {
        bytes
            .as_chunks::<TS_PACKET_LEN>()
            .0
            .iter()
            .map(|data| TsPacket::decode_exact(data.as_slice()).unwrap())
            .filter(|p| p.pid.get() == PID)
            .map(|p| (p.adaptation_field, p.payload))
            .collect::<Vec<_>>()
    };
    let actual = payloads(&out[from..]);
    assert_eq!(actual, payloads(&mux(avc(), BASE)));
    assert_eq!(
        actual[0].0.as_ref().unwrap().pcr.unwrap().ticks_27mhz(),
        (BASE + 2700) * 300
    );
    let before = out.clone();
    assert!(matches!(
        muxer.push_frame(&video(idr.clone(), 2700, 2700), &mut out),
        Err(MpegTsAdapterError::UnsupportedVvc { pid: PID, .. })
    ));
    assert_eq!(out, before);
    muxer
        .push_frame(&video(idr.clone(), 5400, 5400), &mut out)
        .unwrap();
    let maps = out
        .as_chunks::<TS_PACKET_LEN>()
        .0
        .iter()
        .map(|data| TsPacket::decode_exact(data.as_slice()).unwrap())
        .filter(|p| p.pid.get() == DEFAULT_PMT_PID)
        .map(|p| {
            let map = PmtSection::decode_exact(&p.payload[1..]).unwrap();
            assert_eq!(map.pcr_pid.get(), PID);
            assert!(map.streams[0].descriptors.is_empty());
            (map.version_number, map.streams[0].stream_type)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        maps,
        [
            (0, stream_type::VVC),
            (1, stream_type::AVC),
            (2, stream_type::VVC)
        ]
    );
    let frames = trace(&out[before.len()..], 17, Default::default()).unwrap();
    assert_eq!(unit_of(&frames[1].frame), idr);
    assert_eq!(
        frames[1].vvc_source.as_ref().unwrap().pes[0]
            .header
            .pts
            .unwrap()
            .get(),
        BASE + 5400
    );
}

#[test]
fn audio_triggered_pmt_generation_refreshes_video_parameter_sets() {
    let units = vtm_units();
    let mut muxer = MpegTsMuxer::new(MpegTsMuxConfig {
        base_timestamp_ticks: BASE,
        ..Default::default()
    })
    .unwrap();
    let mut raw = BytesMut::new();
    muxer
        .push_frame(&video(units[0].clone(), 0, 0), &mut raw)
        .unwrap();
    let generation = raw.len();
    muxer.push_frame(&aac_config(), &mut raw).unwrap();
    muxer
        .push_frame(&video(units[1].clone(), 3000, 3000), &mut raw)
        .unwrap();
    muxer
        .push_frame(&aac_frame(33_333_333, 0x11), &mut raw)
        .unwrap();
    muxer
        .push_frame(&video(units[2].clone(), 6000, 6000), &mut raw)
        .unwrap();
    let frames = trace(&raw, 19, Default::default()).unwrap();
    assert_eq!(frames.iter().filter(|df| df.is_vvc()).count(), 4);
    let pictures: Vec<_> = frames.iter().filter(|df| df.vvc_source.is_some()).collect();
    assert_eq!(
        pictures
            .iter()
            .map(|df| {
                let src = df.vvc_source.as_ref().unwrap();
                (
                    src.pes[0].header.pts.unwrap().get(),
                    unit_of(&df.frame).is_random_access(),
                )
            })
            .collect::<Vec<_>>(),
        [(BASE, true), (BASE + 3000, false), (BASE + 6000, false)]
    );
    for df in pictures {
        check_source(&raw, df, 0);
    }
    // A reader joining after the PMT update also gets the active parameter sets.
    let raw = &raw[generation..];
    let frames = trace(raw, 19, Default::default()).unwrap();
    assert!(
        frames
            .iter()
            .any(|f| matches!(f.frame, MediaFrame::Audio { .. }))
    );
    let df = frames.iter().find(|df| df.vvc_source.is_some()).unwrap();
    let unit = unit_of(&df.frame);
    assert_eq!(unit.config(), units[1].config());
    assert!(!unit.is_random_access());
    assert!(
        unit.units()
            .iter()
            .any(|(n, ())| n.header().nal_unit_type == VvcNaluType::SpsNut)
    );
    check_source(raw, df, 0);
}

#[test]
fn long_unbounded_pes_retains_early_packet_ids_until_the_au_is_released() {
    let mut payload = VTM[..SECOND].to_vec();
    // Valid Annex B trailing_zero_8bits spanning more than 16,384 packets.
    payload.resize(3 * 1024 * 1024, 0);
    let mut cc = 0;
    let raw = [tables(), pes(PID, &mut cc, Some(BASE), None, &payload)].concat();
    let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
    let mut out = Vec::new();
    demux.push_bytes(&raw, &mut out).unwrap();
    assert!(demux.packet_seq() > 16_384);
    assert!(demux.pending_vvc_packet_seqs().eq(2..demux.packet_seq()));
    let second = encode_video_pes_packets(PID, &mut cc, BASE + 3000, None, &VTM[SECOND..THIRD]);
    demux.push_bytes(&second, &mut out).unwrap();
    assert!(out.is_empty());
    assert!(demux.pending_vvc_packet_seqs().eq(2..demux.packet_seq()));
    let mut frames = Vec::new();
    demux
        .finish_eof_traced(|ev| {
            if let DemuxTraceEvent::Frame(df) = ev {
                frames.push(df);
            }
        })
        .unwrap();
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[1].packet_seqs.first(), Some(&2));
    assert_eq!(gather(&raw, &frames[1].framed_slices), payload);
    assert_eq!(demux.pending_vvc_packet_seqs().count(), 0);
}

#[test]
fn invalid_successor_timestamp_keeps_the_delimited_prefix() {
    let mut cc = 0;
    let raw = [
        tables(),
        // A three-second backwards jump exceeds the permitted preroll.
        pes(PID, &mut cc, Some(270_000), None, &VTM[..SECOND]),
        pes(PID, &mut cc, Some(0), None, &VTM[SECOND..THIRD]),
    ]
    .concat();
    let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
    let mut out = Vec::new();
    assert!(matches!(
        demux.push_bytes(&raw, &mut out),
        Err(MpegTsAdapterError::TimestampOutOfRange)
    ));
    assert_eq!(out.len(), 2);
    assert_eq!(unit_of(&out[1]), &vtm_units()[0]);
    assert_eq!(demux.pending_vvc_packet_seqs().count(), 0);
}

#[test]
fn strict_eof_and_nonvideo_pes_never_commit_partial_vvc() {
    let mut raw = tables();
    raw.extend(pes(PID, &mut 0, Some(BASE), None, &VTM[..SECOND]));
    raw.truncate(raw.len() - TS_PACKET_LEN);
    let strict = MpegTsDemuxConfig {
        strict_eof: true,
        ..Default::default()
    };
    assert!(matches!(
        trace(&raw, 1, strict),
        Err(MpegTsAdapterError::TruncatedAtEof { pid: PID, .. })
    ));
    assert!(trace(&raw, 1, Default::default()).unwrap().is_empty());
    let wrong_id = [
        tables(),
        encode_audio_pes_packets(PID, &mut 0, BASE, &VTM[..SECOND]),
    ]
    .concat();
    assert!(matches!(
        trace(&wrong_id, 1, strict),
        Err(MpegTsAdapterError::UnsupportedVvc { pid: PID, .. })
    ));
}

fn transport_report(error: &MpegTsAdapterError) -> DiagnosticReport {
    DiagnosticReport::capture(error).with_fallback(error.diagnostic_or("mpegts"))
}

fn ffmpeg_input_failure(error: &MpegTsAdapterError, pmt: Option<&SingleStreamPmt>) -> String {
    let stage = "FFmpeg MPEG-TS input rejected before YAMS remux or pixel comparison";
    let report = transport_report(error);
    if let (MpegTsAdapterError::NoSupportedElementaryStreams, Some(es)) = (error, pmt) {
        return format!(
            "{stage}: PMT PID {}, ES PID {}, expected VVC stream_type={:#04x}, actual stream_type={:#04x}, program descriptors={}, ES descriptors={}: {report}",
            es.pmt_pid,
            es.es_pid,
            stream_type::VVC,
            es.stream_type,
            es.program_descriptors,
            es.es_descriptors
        );
    }
    match find_source::<VvcCodecError>(error) {
        Some(VvcCodecError::AnnexB { offset, .. }) => {
            format!("{stage}: H.266 Annex B at AU byte {offset}: {report}")
        }
        _ => format!("{stage}: {report}"),
    }
}

#[test]
fn private_pes_pmt_does_not_identify_vvc_by_payload() {
    // #780. The two captured PMT sections have the same PID layout but
    // different stream types and CRCs. Keep the VTM picture identical.
    const PRIVATE: &[u8] = &[
        0x02, 0xb0, 0x12, 0x00, 0x01, 0xc1, 0x00, 0x00, 0xe1, 0x00, 0xf0, 0x00, 0x06, 0xe1, 0x00,
        0xf0, 0x00, 0xbe, 0x7f, 0xa0, 0x52,
    ];
    const VVC: &[u8] = &[
        0x02, 0xb0, 0x12, 0x00, 0x01, 0xc1, 0x00, 0x00, 0xe1, 0x00, 0xf0, 0x00, 0x33, 0xe1, 0x00,
        0xf0, 0x00, 0x57, 0x31, 0x4b, 0xff,
    ];
    let transport = |section: &[u8]| {
        [
            encode_pat(DEFAULT_PMT_PID, 0),
            wrap_psi_packet(Pid::new(DEFAULT_PMT_PID).unwrap(), 0, section),
            pes(PID, &mut 0, Some(BASE), None, &VTM[..SECOND]),
        ]
        .concat()
    };
    let strict = MpegTsDemuxConfig {
        strict_eof: true,
        ..Default::default()
    };
    let mut pmt = None;
    let frames = trace_with_pmt(&transport(VVC), 1, strict, &mut pmt).unwrap();
    assert_eq!(pmt.as_ref().unwrap().stream_type, stream_type::VVC);
    assert_eq!(frames.len(), 2);
    assert_eq!(unit_of(&frames[1].frame), &vtm_units()[0]);

    let raw = transport(PRIVATE);
    let mut demux = MpegTsStreamDemuxEngine::new(strict);
    let mut out = Vec::new();
    demux.push_bytes(&raw, &mut out).unwrap();
    assert!(matches!(
        demux.finish_eof(&mut out),
        Err(MpegTsAdapterError::NoSupportedElementaryStreams)
    ));
    assert!(out.is_empty());
    let Err(error) = trace_with_pmt(&raw, 1, strict, &mut pmt) else {
        panic!("a private PES declaration must not select VVC")
    };
    assert!(matches!(
        error,
        MpegTsAdapterError::NoSupportedElementaryStreams
    ));
    assert_eq!(
        pmt.as_ref().unwrap().stream_type,
        stream_type::PES_PRIVATE_DATA
    );
    let message = ffmpeg_input_failure(&error, pmt.as_ref());
    for field in [
        "mpegts.no_supported_streams",
        "PMT PID 4096",
        "ES PID 256",
        "expected VVC stream_type=0x33",
        "actual stream_type=0x06",
        "program descriptors=0",
        "ES descriptors=0",
    ] {
        assert!(message.contains(field), "{message}");
    }
    assert!(
        !ffmpeg_input_failure(&MpegTsAdapterError::TimestampOutOfRange, pmt.as_ref())
            .contains("stream_type")
    );
    let no_pmt = encode_pat(DEFAULT_PMT_PID, 0);
    assert!(
        trace_with_pmt(&no_pmt, 1, strict, &mut pmt)
            .unwrap()
            .is_empty()
    );
    assert!(pmt.is_none());
    assert!(!ffmpeg_input_failure(&error, pmt.as_ref()).contains("stream_type"));
}

#[test]
fn redundant_sps_still_requires_annex_b_zero_byte_before_the_original_vtm_picture() {
    use yams_diagnostics::{Field, Value};

    // #755. Model the two observed FFmpeg extradata layouts, independently
    // of the installed FFmpeg. The source AU after the copies is identical.
    let source = VvcAnnexB::decode_exact(VTM).unwrap();
    let [aud, sps, pps, ..] = source.units() else {
        panic!("missing VTM parameter sets")
    };
    let transport = |prefix: &[u8], payload_len: usize| {
        let mut body = VTM[aud.packet.clone()].to_vec();
        body[6] = 0xa8; // Generic IRAP AUD, any picture type.
        for set in [sps, pps] {
            body.extend_from_slice(prefix);
            body.extend_from_slice(&VTM[set.nal_range.clone()]);
            body.push(0); // Trailing zero retained by the extradata extractor.
        }
        body.extend_from_slice(&VTM[..SECOND]);
        assert_eq!(body.len(), payload_len);
        // Keep the first video PES at packet 3, without needing an SDT.
        [
            TsPacket::null_packet(0).encode_to_bytes().unwrap().to_vec(),
            tables(),
            encode_video_pes_packets(PID, &mut 0, BASE, None, &body),
        ]
        .concat()
    };
    let strict = MpegTsDemuxConfig {
        strict_eof: true,
        ..Default::default()
    };
    let valid = transport(&[0, 0, 0, 1], 510);
    let frames = trace(&valid, 1, strict).unwrap();
    assert_eq!(frames.len(), 2);
    check_source(&valid, &frames[1], 3);
    assert_eq!(unit_of(&frames[1].frame), &vtm_units()[0]);

    let malformed = transport(&[0, 0, 1], 508);
    let mut demux = MpegTsStreamDemuxEngine::new(strict);
    let mut out = Vec::new();
    let plain = demux
        .push_bytes(&malformed, &mut out)
        .and_then(|_| demux.finish_eof(&mut out))
        .unwrap_err();
    assert!(
        out.is_empty(),
        "malformed copies must not publish a configuration or picture"
    );
    let traced = trace(&malformed, 1, strict).unwrap_err();
    for error in [&plain, &traced] {
        assert!(matches!(
            error,
            MpegTsAdapterError::DecodeVideoAccessUnit(_)
        ));
        assert!(matches!(
            find_source::<VvcCodecError>(error),
            Some(VvcCodecError::AnnexB { offset: 7, .. })
        ));
        let report = DiagnosticReport::capture(error);
        assert!(!report.truncated(), "{report}");
        assert_eq!(report.code(), "vvc.annex_b");
        let fields = report.reason().unwrap().fields();
        assert!(fields.contains(&Field {
            key: "offset",
            value: Value::Unsigned(7)
        }));
        assert!(fields.contains(&Field {
            key: "reason",
            value: Value::Label("missing_required_zero_byte")
        }));
        let frame = report
            .frames()
            .iter()
            .find(|frame| frame.operation() == "mpegts.vvc.annex_b")
            .unwrap();
        assert!(frame.fields().contains(&Field {
            key: "pid",
            value: PID.into()
        }));
        assert!(frame.fields().contains(&Field {
            key: "packet_seq",
            value: Value::Unsigned(3)
        }));
        let message = ffmpeg_input_failure(error, None);
        for detail in [
            "FFmpeg MPEG-TS input",
            "AU byte 7",
            "missing_required_zero_byte",
        ] {
            assert!(message.contains(detail), "{message}");
        }
    }
}

fn ffmpeg(stage: &str, args: &[&str], input: &[u8]) -> Vec<u8> {
    let mut cmd = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-xerror"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("{stage}: could not start FFmpeg: {error}"));
    let write = cmd.stdin.take().unwrap().write_all(input);
    let out = cmd
        .wait_with_output()
        .unwrap_or_else(|error| panic!("{stage}: could not collect FFmpeg output: {error}"));
    assert!(
        out.status.success(),
        "{stage}: FFmpeg exited with {}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    write.unwrap_or_else(|error| panic!("{stage}: could not write FFmpeg input: {error}"));
    out.stdout
}

#[test]
#[ignore = "requires FFmpeg with raw VVC demux, decode and MPEG-TS stream copy as PMT type 0x33"]
fn ffmpeg_vtm_transport_demux_remux_and_pixel_equivalence() {
    let raw = ffmpeg(
        "FFmpeg VTM to MPEG-TS stream copy",
        &[
            "-r",
            "30",
            "-f",
            "vvc",
            "-i",
            "pipe:0",
            "-map",
            "0:v:0",
            "-c",
            "copy",
            "-bsf:v",
            "setts=pts=N/(30*TB):dts=N/(30*TB):duration=1/(30*TB)",
            "-f",
            "mpegts",
            "pipe:1",
        ],
        VTM,
    );
    let mut pmt = None;
    let traced = trace_with_pmt(
        &raw,
        1,
        MpegTsDemuxConfig {
            strict_eof: true,
            ..Default::default()
        },
        &mut pmt,
    )
    .unwrap_or_else(|error| panic!("{}", ffmpeg_input_failure(&error, pmt.as_ref())));
    assert_eq!(traced.len(), 4, "FFmpeg MPEG-TS input frame count");
    let expected = vtm_units();
    for (i, df) in traced[1..].iter().enumerate() {
        let src = df
            .vvc_source
            .as_ref()
            .expect("missing FFmpeg input VVC source");
        assert_eq!(df.pid.get(), PID, "FFmpeg input PID");
        assert_eq!(unit_of(&df.frame), &expected[i], "FFmpeg input picture {i}");
        assert_eq!(src.pes.len(), 1, "FFmpeg input PES count for picture {i}");
        assert_eq!(
            src.pes[0]
                .header
                .pts
                .expect("missing FFmpeg input PTS")
                .get(),
            BASE + i as u64 * 3_000,
            "FFmpeg input PTS for picture {i}"
        );
        let prefix = src
            .nals
            .iter()
            .take_while(|n| n.unit_index.is_none())
            .count();
        check_source(&raw, df, prefix);
    }
    let remuxed = mux(traced.into_iter().map(|df| df.frame), BASE);
    let reread = trace(&remuxed, 197, Default::default()).unwrap_or_else(|error| {
        panic!(
            "YAMS MPEG-TS remux readback failed: {}",
            transport_report(&error)
        )
    });
    assert_eq!(reread.len(), 4, "YAMS MPEG-TS remux frame count");
    for (i, df) in reread[1..].iter().enumerate() {
        check_source(&remuxed, df, 0);
        assert_eq!(unit_of(&df.frame), &expected[i], "YAMS remux picture {i}");
        assert_eq!(
            df.vvc_source.as_ref().unwrap().pes[0]
                .header
                .pts
                .expect("missing YAMS remux PTS")
                .get(),
            BASE + i as u64 * 3_000,
            "YAMS remux PTS for picture {i}"
        );
    }
    let pixels = |stage, format, input: &[u8]| {
        ffmpeg(
            stage,
            &[
                "-f",
                format,
                "-i",
                "pipe:0",
                "-map",
                "0:v:0",
                "-pix_fmt",
                "yuv420p10le",
                // A two-picture TS is too short for frame-rate estimation.
                // Compare decoded pictures without CFR duplication.
                "-fps_mode",
                "passthrough",
                "-f",
                "rawvideo",
                "pipe:1",
            ],
            input,
        )
    };
    let reference = pixels("VTM reference decode", "vvc", VTM);
    assert_eq!(
        reference.len(),
        3 * 128 * 96 * 3,
        "VTM reference decoded byte count"
    );
    let decoded = pixels("YAMS MPEG-TS remux decode", "mpegts", &remuxed);
    assert_eq!(
        decoded.len(),
        reference.len(),
        "YAMS remux decoded byte count"
    );
    assert!(
        decoded == reference,
        "YAMS remux pixels differ from the VTM reference"
    );

    let [first, second] = tid1_prefix_aps_units();
    let raw = mux([video(first, 0, 0), video(second, 3000, 3000)], BASE);
    let decoded = pixels("YAMS temporal-ID 1 prefix APS decode", "mpegts", &raw);
    assert_eq!(
        decoded.len(),
        2 * 128 * 96 * 3,
        "prefix APS decoded byte count"
    );
    assert!(
        decoded == reference[..decoded.len()],
        "prefix APS pixels differ from the VTM reference"
    );
}
