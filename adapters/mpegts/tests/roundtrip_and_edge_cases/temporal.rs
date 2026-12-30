//! Independent transport fixtures. No MPEG-TS muxer state is shared with the demuxer.
use super::*;
use mpegts_formats::{AdaptationField, Pcr, TsDescriptor, VvcTemporalRange, psi::VvcTemporalPlan};

const VVENC: &[u8] = include_bytes!("../../../../codec/vvc/tests/vvenc-b.vvc");
const MID: u16 = PID + 1;
const HIGH: u16 = PID + 2;
const STEP: u64 = 3000;
const POC: [u64; 12] = [7, 3, 1, 0, 2, 5, 4, 6, 11, 9, 8, 10];
const TID: [u8; 12] = [0, 3, 4, 5, 5, 4, 5, 5, 3, 4, 5, 5];

fn pid(n: u16) -> Pid {
    Pid::new(n).unwrap()
}

fn declarations(ranges: &[(u16, u8, u8)]) -> Vec<PmtStream> {
    let plan = VvcTemporalPlan::try_new(
        pid(PID),
        ranges
            .iter()
            .map(|&(p, lo, hi)| (pid(p), VvcTemporalRange::try_new(lo, hi).unwrap())),
    )
    .unwrap();
    let TsDescriptor::VvcVideo(video) =
        TsDescriptor::decode_exact(&[0x39, 6, 2, 0, 0xb0, 64, 0x1f, 0xb1][..]).unwrap()
    else {
        unreachable!()
    };
    ranges
        .iter()
        .map(|&(p, ..)| plan.pmt_stream(pid(p), video.clone()).unwrap())
        .collect()
}

fn implicit_pair() -> Vec<PmtStream> {
    vec![
        stream(PID, stream_type::VVC),
        stream(HIGH, stream_type::VVC_TEMPORAL_SUBSET),
    ]
}

fn update(streams: Vec<PmtStream>, version: u8, cc: u8) -> Vec<u8> {
    let section = PmtSection::new(1, version, pid(PID), vec![], streams).unwrap();
    wrap_psi_packet(
        pid(DEFAULT_PMT_PID),
        cc,
        &section.encode_to_bytes().unwrap(),
    )
}

fn start(streams: Vec<PmtStream>) -> Vec<u8> {
    [encode_pat(DEFAULT_PMT_PID, 0), update(streams, 0, 0)].concat()
}

fn body(unit: &VvcAccessUnit) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut append = |n: &codec_vvc::VvcNalUnit| {
        bytes.extend_from_slice(&[0, 0, 0, 1]);
        bytes.extend(n.encode_to_bytes().unwrap());
    };
    if unit.units()[0].0.header().nal_unit_type != VvcNaluType::AudNut {
        append(&unit.make_aud().unwrap());
    }
    for (nal, ()) in unit.units() {
        append(nal);
    }
    bytes
}

fn assemble_pictures(bytes: &[u8]) -> Vec<VvcAccessUnit> {
    let input = VvcAnnexB::decode_exact(bytes).unwrap();
    let mut assembler = VvcAccessUnitAssembler::default();
    let mut units: Vec<_> = input
        .units()
        .iter()
        .filter_map(|n| assembler.push(n.nal.clone(), ()).unwrap())
        .collect();
    units.extend(assembler.finish().unwrap());
    units
}

fn pictures() -> Vec<Vec<u8>> {
    let units = assemble_pictures(VVENC);
    assert_eq!(
        units
            .iter()
            .map(VvcAccessUnit::temporal_id)
            .collect::<Vec<_>>(),
        TID
    );
    units.iter().map(body).collect()
}

fn send(p: u16, cc: &mut u8, base: u64, i: usize, bytes: &[u8]) -> Vec<u8> {
    pes(
        p,
        cc,
        Some(base + POC[i] * STEP),
        Some(base + i as u64 * STEP),
        bytes,
    )
}

#[test]
fn hrd_management_on_a_subset_covers_the_base_and_reuses_its_buffering_period() {
    use mpegts_formats::{VvcClock, VvcTimingAndHrdDescriptor, VvcTimingInfo};
    let streams = |split: bool, managed, clock| {
        let mut streams = if split {
            implicit_pair()
        } else {
            vec![stream(PID, stream_type::VVC)]
        };
        streams
            .last_mut()
            .unwrap()
            .descriptors
            .push(TsDescriptor::VvcTimingAndHrd(VvcTimingAndHrdDescriptor {
                hrd_management_valid_flag: managed,
                picture_and_timing_info: clock,
            }));
        start(streams)
    };

    let sample = include_bytes!("../../../../codec/vvc/tests/vtm-hrd-6.vvc");
    let units = assemble_pictures(sample);
    assert_eq!(units.len(), 6);
    assert!(units.iter().all(VvcAccessUnit::has_nal_hrd_timing));

    // First VTM IDR, independently decoded by VTM 24.0 with identical DPH.
    // Keep the VCL HRD model and PT but remove the NAL schedule from
    // all five SPS rows and its 32 initial-delay bits from the BP.
    let mut vcl = sample[..612].to_vec();
    vcl[226] = 18;
    vcl[227] &= 0x7f;
    vcl.drain(240..244);
    vcl.splice(
        135..201,
        [
            0x01, 0x81, 0xb8, 0x40, 0x00, 0x12, 0x4f, 0x80, 0x27, 0x14, 0x40, 0x00, 0x24, 0x9f,
            0x00, 0x4e, 0x29, 0x00, 0x01, 0x24, 0xf8, 0x02, 0x71, 0x50, 0x00, 0x24, 0x9f, 0x00,
            0x4e, 0x2c, 0x00, 0x12, 0x4f, 0x80, 0x27, 0x10, 0x80,
        ],
    );
    let vcl = assemble_pictures(&vcl);
    assert_eq!(vcl.len(), 1);
    assert!(!vcl[0].has_nal_hrd_timing());
    let mut no_pt = sample[..612].to_vec();
    no_pt.drain(250..265);
    let no_pt = assemble_pictures(&no_pt);
    assert_eq!(no_pt.len(), 1);
    assert!(!no_pt[0].has_nal_hrd_timing());

    for split in [false, true] {
        let mut raw = streams(split, true, None);
        let mut cc = [0; 2];
        for (i, (unit, poc)) in units.iter().zip([0, 4, 2, 1, 3, 5]).enumerate() {
            let higher = split && unit.temporal_id() > 2;
            raw.extend(pes(
                if higher { HIGH } else { PID },
                &mut cc[usize::from(higher)],
                Some(BASE + (poc + 4) * STEP),
                Some(BASE + i as u64 * STEP),
                &body(unit),
            ));
        }
        let frames = trace(&raw, 71, Default::default()).unwrap();
        assert_eq!(
            frames
                .iter()
                .filter(|f| matches!(f.frame, MediaFrame::Video { .. }))
                .count(),
            6
        );

        for (unit, has_pt) in [(&vcl[0], true), (&no_pt[0], false)] {
            let packet = pes(PID, &mut 0, Some(BASE + 4 * STEP), Some(BASE), &body(unit));
            let mut leak = streams(split, false, None);
            leak.extend_from_slice(&packet);
            let result = trace(&leak, 53, Default::default());
            if has_pt {
                result.unwrap();
            } else {
                // H.266 requires PT once a BP is active, even on the leak path.
                assert!(
                    matches!(result, Err(MpegTsAdapterError::UnsupportedVvc { pid: PID, reason }) if reason.contains("missing PT"))
                );
            }
            let mut managed = streams(split, true, None);
            managed.extend_from_slice(&packet);
            let error = trace(&managed, 53, Default::default()).unwrap_err();
            assert!(
                matches!(error, MpegTsAdapterError::UnsupportedVvc { pid: PID, reason } if reason.contains("NAL HRD")),
                "{error:?}"
            );
        }

        // A higher representation includes every T0 AU, even before
        // that subset's first PES and with no explicit temporal ranges.
        for (managed, clock, bytes, reason) in [
            (true, None, pictures().remove(0), "NAL HRD"),
            (
                false,
                Some(VvcTimingInfo {
                    clock: VvcClock::Khz90,
                    num_units_in_tick: 1001.try_into().unwrap(),
                }),
                timed_vtm_picture(30_000, &[0x31]),
                "time_scale",
            ),
        ] {
            let mut raw = streams(split, managed, clock);
            raw.extend(pes(PID, &mut 0, Some(BASE), Some(BASE), &bytes));
            let error = trace(&raw, 53, Default::default()).unwrap_err();
            assert!(
                matches!(error, MpegTsAdapterError::UnsupportedVvc{pid:PID,reason:why} if why.contains(reason)),
                "{error:?}"
            );
        }
    }
}

fn collect(frames: &mut Vec<DemuxedFrame>) -> impl FnMut(DemuxTraceEvent<'_>) {
    |event| {
        if let DemuxTraceEvent::Frame(df) = event {
            frames.push(*df)
        }
    }
}

fn clock_packet(p: u16, ticks: u64) -> Vec<u8> {
    let af = AdaptationField {
        pcr: Some(Pcr::new(Timestamp33::new_masked(ticks).get(), 0).unwrap()),
        ..Default::default()
    };
    TsPacket::pack_payload(pid(p), false, 0, Some(af), &[])
        .unwrap()
        .0
        .encode_to_bytes()
        .unwrap()
        .to_vec()
}

#[test]
fn vvenc_three_pids_merge_by_wrapped_dts_independent_of_arrival_pmt_and_pts_order() {
    let bytes = pictures();
    let base = (1u64 << 33) - STEP * 2;
    let streams = declarations(&[(HIGH, 5, 5), (MID, 4, 4), (PID, 0, 3)]);
    let mut raw = start(streams);
    let pids = [
        PID, PID, MID, HIGH, HIGH, MID, HIGH, HIGH, PID, MID, HIGH, HIGH,
    ];
    for p in [HIGH, MID, PID] {
        let mut cc = 14;
        for (i, data) in bytes.iter().enumerate().filter(|(i, _)| pids[*i] == p) {
            raw.extend(send(p, &mut cc, base, i, data));
        }
    }
    let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
    let mut frames = vec![];
    for part in raw.chunks(19) {
        demux.push_bytes_traced(part, collect(&mut frames)).unwrap();
    }
    assert_eq!(demux.stream_info().unwrap().video_pid, Some(pid(PID)));
    assert_eq!(
        frames.len(),
        1 + 8,
        "a known but incomplete earlier head blocks output"
    );
    demux.finish_eof_traced(collect(&mut frames)).unwrap();
    assert_eq!(frames.len(), 1 + bytes.len());
    assert_eq!(demux.total_buffered_bytes(), 0);
    assert_eq!(demux.pending_vvc_packet_seqs().next(), None);
    assert!(frames[0].is_synthesized_config);
    assert_eq!(frames[0].physical_pid, pid(PID));
    assert_eq!(frames[0].vvc_config_generation, Some(1));
    for (i, df) in frames[1..].iter().enumerate() {
        assert_eq!(df.pid, pid(PID));
        assert_eq!(df.physical_pid, pid(pids[i]));
        assert_eq!(df.vvc_config_generation, Some(1));
        assert_eq!(df.dts_ticks_rel, i as u64 * STEP);
        assert_eq!(df.pts_ticks_rel, POC[i] * STEP);
        let au = unit_of(&df.frame);
        assert_eq!(au.temporal_id(), TID[i]);
        if i != 0 {
            assert!(au.follows(&unit_of(&frames[i].frame).position()));
        }
        assert_eq!(gather(&raw, &df.framed_slices), bytes[i]);
        for &seq in &df.packet_seqs {
            let offset = seq as usize * TS_PACKET_LEN;
            let packet = TsPacket::decode_exact(&raw[offset..offset + TS_PACKET_LEN]).unwrap();
            assert_eq!(packet.pid, df.physical_pid);
        }
        check_source(&raw, df, 0);
    }
    let mut plain = MpegTsStreamDemuxEngine::new(Default::default());
    let mut output = vec![];
    plain.push_bytes(&raw, &mut output).unwrap();
    plain.finish_eof(&mut output).unwrap();
    assert_eq!(output.len(), frames.len());
    for (plain, traced) in output.iter().zip(&frames) {
        assert_eq!(
            plain.get_presentation_timestamp_ns(),
            traced.frame.get_presentation_timestamp_ns()
        );
        assert_eq!(
            plain.get_decode_timestamp_ns(),
            traced.frame.get_decode_timestamp_ns()
        );
        if !traced.is_synthesized_config {
            assert_eq!(unit_of(plain), unit_of(&traced.frame));
        }
    }
}

#[test]
fn implicit_pair_preserves_cross_pid_parameter_activation_and_generations() {
    let [idr, trail] = tid1_prefix_aps_units();
    let raw = [
        start(implicit_pair()),
        pes(HIGH, &mut 9, Some(BASE + STEP), None, &body(&trail)),
        pes(PID, &mut 1, Some(BASE), None, &body(&idr)),
    ]
    .concat();
    let frames = trace(&raw, 17, Default::default()).unwrap();
    assert_eq!(frames.len(), 4);
    for (i, pair) in frames.as_chunks::<2>().0.iter().enumerate() {
        assert!(pair[0].is_synthesized_config);
        for df in pair {
            assert_eq!(df.pid, pid(PID));
            assert_eq!(df.physical_pid, pid([PID, HIGH][i]));
            assert_eq!(df.vvc_config_generation, Some(i as u64 + 1));
            assert!(!df.after_discontinuity);
        }
        check_source(&raw, &pair[1], 0);
    }
    assert_eq!(unit_of(&frames[1].frame), &idr);
    assert_eq!(unit_of(&frames[3].frame), &trail);
    assert!(unit_of(&frames[3].frame).follows(&unit_of(&frames[1].frame).position()));
}

#[test]
fn pending_packets_include_each_physical_pid_and_mixed_pes_until_ordered_delivery() {
    let pictures = pictures();
    let mut cc = 10;
    let (first, second) = (&pictures[1], &pictures[2]);
    // The PES whose header is split across TS packets ends in the next
    // AUD prefix. Its timestamp belongs to that second AU only.
    let mixed = [&first[5..], &second[..2]].concat();
    let header = PesHeader::with_timestamps(
        stream_id::VIDEO_MIN,
        mixed.len(),
        Some(Timestamp33::new_masked(BASE + POC[2] * STEP)),
        Some(Timestamp33::new_masked(BASE + 2 * STEP)),
        false,
    )
    .unwrap()
    .encode_to_bytes()
    .unwrap();
    let mut raw = start(implicit_pair());
    raw.extend(send(HIGH, &mut cc, BASE, 1, &first[..5]));
    let (head, _) = TsPacket::pack_payload(pid(HIGH), true, cc, None, &header[..4]).unwrap();
    cc += 1;
    raw.extend(head.encode_to_bytes().unwrap());
    let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
        strict_eof: true,
        ..Default::default()
    });
    let mut frames = vec![];
    demux.push_bytes_traced(&raw, collect(&mut frames)).unwrap();
    demux.finish_segment_traced(collect(&mut frames)).unwrap();
    assert_eq!(demux.pending_vvc_packet_seqs().collect::<Vec<_>>(), [2, 3]);
    assert_eq!(demux.pending_vvc_dts_ns(), None);
    assert_eq!(demux.origin_ticks(), None);
    let split = raw.len();
    let root = send(PID, &mut 7, BASE, 0, &pictures[0]);
    raw.extend_from_slice(&root[..TS_PACKET_LEN]);
    let tail = [&header[4..], &mixed].concat();
    raw.extend(
        packetize_bytes(pid(HIGH), &mut cc, false, None, &tail)
            .unwrap()
            .concat(),
    );
    // No AU commences in this last continuation, even though it carries a
    // timestamp that would precede every valid DTS in this recording.
    raw.extend(pes(HIGH, &mut cc, Some(1), None, &second[2..]));
    raw.extend_from_slice(&root[TS_PACKET_LEN..]);
    demux
        .push_bytes_traced(&raw[split..], collect(&mut frames))
        .unwrap();
    demux.finish_segment_traced(collect(&mut frames)).unwrap();
    assert!(frames.is_empty());
    assert_eq!(
        demux.total_buffered_bytes(),
        pictures[..3].iter().map(Vec::len).sum::<usize>()
    );
    assert_eq!(demux.pending_vvc_dts_ns(), Some(0));
    assert_eq!(
        demux.pending_vvc_packet_seqs().collect::<Vec<_>>(),
        (2..(raw.len() / TS_PACKET_LEN) as u64).collect::<Vec<_>>()
    );
    demux.finish_eof_traced(collect(&mut frames)).unwrap();
    assert_eq!(demux.pending_vvc_packet_seqs().next(), None);
    assert_eq!(frames.len(), 4);
    for (i, df) in frames[1..].iter().enumerate() {
        assert_eq!(df.physical_pid.get(), if i == 0 { PID } else { HIGH });
        assert_eq!(df.dts_ticks_rel, i as u64 * STEP);
        assert_eq!(df.pts_ticks_rel, POC[i] * STEP);
        assert_eq!(gather(&raw, &df.framed_slices), pictures[i]);
        check_source(&raw, df, 0);
    }
    let before = &frames[2].vvc_source.as_ref().unwrap().pes[1];
    let after = &frames[3].vvc_source.as_ref().unwrap().pes[0];
    assert_eq!(before.header_slices.len(), 2);
    assert_eq!(before.header_slices, after.header_slices);
    assert_eq!(before.pes_range.end, after.pes_range.start);
    assert_eq!(after.pes_range.len(), 2);
}

#[test]
fn pending_dts_uses_the_first_timed_head_on_each_pid_without_committing_the_clock() {
    let units = pictures();
    let base = (1_u64 << 33) - STEP / 2;
    let mut high = 0;
    let mut raw = [
        start(implicit_pair()),
        send(HIGH, &mut high, base, 1, &units[1]),
        send(HIGH, &mut high, base, 2, &units[2]),
    ]
    .concat();
    let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
    let mut frames = vec![];
    demux.push_bytes_traced(&raw, collect(&mut frames)).unwrap();
    // A subset received first cannot establish the origin of the program.
    assert_eq!(demux.pending_vvc_dts_ns(), None);
    assert_eq!(demux.origin_ticks(), None);
    demux.set_origin_ticks(i128::from(base));
    let next = ticks_to_ns_u64(STEP.into()).unwrap();
    assert_eq!(demux.pending_vvc_dts_ns(), Some(next));

    let mut pes = PesHeader::with_timestamps(
        stream_id::VIDEO_MIN,
        units[0].len(),
        Some(Timestamp33::new_masked(base + POC[0] * STEP)),
        Some(Timestamp33::new_masked(base)),
        false,
    )
    .unwrap()
    .encode_to_bytes()
    .unwrap()
    .to_vec();
    let body = pes.len() + VvcAnnexB::START_CODE_WITH_ZERO_BYTE_LEN;
    pes.extend_from_slice(&units[0]);
    let mut cc = 0;
    for (start, part, expected) in [
        (true, &pes[..4], None),
        (false, &pes[4..body], Some(0)),
        (false, &pes[body..], Some(0)),
    ] {
        let packet = packetize_bytes(pid(PID), &mut cc, start, None, part)
            .unwrap()
            .concat();
        raw.extend(&packet);
        demux
            .push_bytes_traced(&packet, collect(&mut frames))
            .unwrap();
        assert_eq!(demux.pending_vvc_dts_ns(), expected);
        assert_eq!(demux.origin_ticks(), Some(base.into()));
        assert_eq!(demux.pending_vvc_dts_ns(), expected);
        assert!(demux.pending_vvc_packet_seqs().next().is_some());
        assert!(frames.is_empty());
    }
    for i in 0..3 {
        let pending = demux.pending_vvc_dts_ns().unwrap();
        let clock = clock_packet(PID, base + i * STEP);
        raw.extend(&clock);
        demux
            .push_bytes_traced(&clock, collect(&mut frames))
            .unwrap();
        let df = frames.last().unwrap();
        assert_eq!(df.dts_ticks_rel, i * STEP);
        assert_eq!(df.frame.get_decode_timestamp_ns(), pending);
        check_source(&raw, df, 0);
    }
    assert_eq!(demux.pending_vvc_dts_ns(), None);
    assert_eq!(demux.pending_vvc_packet_seqs().next(), None);
    assert_eq!(demux.total_buffered_bytes(), 0);
}

#[test]
fn sparse_subset_waits_for_selected_pcr_and_never_closes_a_partial_pes() {
    let base = (1u64 << 33) - 1;
    let mut cc = 0;
    let input = [
        start(implicit_pair()),
        pes(PID, &mut cc, Some(base), None, &VTM[..SECOND]),
        pes(PID, &mut cc, Some(base + STEP), None, &VTM[SECOND..THIRD]),
        clock_packet(MID, base + 90),
        clock_packet(PID, base - 1),
    ]
    .concat();
    let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
    let mut frames = vec![];
    demux
        .push_bytes_traced(&input, collect(&mut frames))
        .unwrap();
    demux.finish_segment_traced(collect(&mut frames)).unwrap();
    assert!(frames.is_empty());
    demux
        .push_bytes_traced(&clock_packet(PID, base + 1), collect(&mut frames))
        .unwrap();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[1].dts_ticks_rel, 0);
    assert_eq!(demux.total_buffered_bytes(), THIRD - SECOND);
    demux.finish_eof_traced(collect(&mut frames)).unwrap();
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[2].dts_ticks_rel, STEP);

    let mut strict = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
        strict_eof: true,
        ..Default::default()
    });
    frames.clear();
    strict
        .push_bytes_traced(&input, collect(&mut frames))
        .unwrap();
    let fragment =
        TsPacket::pack_payload(pid(HIGH), true, 3, None, &[0, 0, 1, stream_id::VIDEO_MIN])
            .unwrap()
            .0
            .encode_to_bytes()
            .unwrap();
    strict
        .push_bytes_traced(&fragment, collect(&mut frames))
        .unwrap();
    strict
        .push_bytes_traced(&clock_packet(PID, base + STEP), collect(&mut frames))
        .unwrap();
    strict.finish_segment_traced(collect(&mut frames)).unwrap();
    assert!(frames.is_empty());
    assert!(matches!(
        strict.finish_eof_traced(collect(&mut frames)),
        Err(MpegTsAdapterError::TruncatedAtEof { pid: HIGH, .. })
    ));
    assert!(frames.is_empty());
}

#[test]
fn sparse_queue_charges_all_packet_references_and_releases_after_failure() {
    let mut cc = 0;
    let raw = [
        start(implicit_pair()),
        pes(PID, &mut cc, Some(BASE), None, &VTM[..SECOND]),
        pes(PID, &mut cc, Some(BASE + STEP), None, &VTM[SECOND..THIRD]),
        pes(PID, &mut cc, Some(BASE + 2 * STEP), None, &VTM[THIRD..]),
    ]
    .concat();
    let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
        max_pes_packets: 3,
        ..Default::default()
    });
    let mut frames = vec![];
    assert!(matches!(
        demux.push_bytes_traced(&raw, collect(&mut frames)),
        Err(MpegTsAdapterError::PesPacketBudgetExceeded {
            pid: PID,
            packets: 4,
            max_packets: 3
        })
    ));
    assert!(frames.is_empty());
    assert_eq!(demux.pending_vvc_packet_seqs().next(), None);
    assert_eq!(demux.total_buffered_bytes(), 0);
}

#[test]
fn audio_only_updates_keep_queued_pictures_and_both_cc_trackers() {
    let bytes = pictures();
    let mut streams = implicit_pair();
    streams.reverse();
    streams.push(stream(MID, stream_type::AAC_ADTS));
    let mut base_cc = 13;
    let mut high_cc = 2;
    let prefix = [
        start(implicit_pair()),
        send(HIGH, &mut high_cc, BASE, 1, &bytes[1]),
        send(HIGH, &mut high_cc, BASE, 2, &bytes[2]),
        send(PID, &mut base_cc, BASE, 0, &bytes[0]),
        update(streams, 1, 1),
    ]
    .concat();
    let strict = MpegTsDemuxConfig {
        cc_policy: CcDiscontinuityPolicy::Fail,
        ..Default::default()
    };
    let raw = [prefix.clone(), send(HIGH, &mut high_cc, BASE, 3, &bytes[3])].concat();
    let frames = trace(&raw, 47, strict).unwrap();
    assert_eq!(frames.len(), 5);
    assert!(
        frames
            .iter()
            .all(|df| !df.after_discontinuity && df.vvc_config_generation == Some(1))
    );
    for (i, df) in frames[1..].iter().enumerate() {
        assert_eq!(gather(&raw, &df.framed_slices), bytes[i]);
    }
    for p in [PID, HIGH] {
        let raw = [prefix.clone(), send(p, &mut 9, BASE, 3, &bytes[3])].concat();
        assert!(
            matches!(trace(&raw, 29, strict), Err(MpegTsAdapterError::ContinuityDiscontinuity { pid: bad, .. }) if bad == p)
        );
    }
}

#[test]
fn gap_on_a_subset_or_replacing_only_that_pid_retires_the_whole_generation() {
    let [idr, trail] = tid1_prefix_aps_units();
    let idr_bytes = body(&idr);
    let trail_bytes = body(&trail);
    for remap in [false, true] {
        let mut base_cc = 1;
        let mut high_cc = 8;
        let mut raw = [
            start(implicit_pair()),
            pes(PID, &mut base_cc, Some(BASE), None, &idr_bytes),
            pes(HIGH, &mut high_cc, Some(BASE + STEP), None, &trail_bytes),
            pes(PID, &mut base_cc, Some(BASE + 2 * STEP), None, &idr_bytes),
        ]
        .concat();
        let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
            cc_policy: if remap {
                CcDiscontinuityPolicy::Fail
            } else {
                CcDiscontinuityPolicy::DropPesAndRecover
            },
            ..Default::default()
        });
        let mut frames = vec![];
        demux.push_bytes_traced(&raw, collect(&mut frames)).unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[1].vvc_config_generation, Some(1));
        assert!(demux.pending_vvc_packet_seqs().next().is_some());
        let offset = raw.len();
        let high_pid = if remap {
            let mut replacement = implicit_pair();
            replacement[1].elementary_pid = pid(MID);
            raw.extend(update(replacement, 1, 1));
            base_cc = 13;
            MID
        } else {
            HIGH
        };
        high_cc = (high_cc + 3) & 15;
        // An enhancement AU and a base non-IDR from the old sequence can
        // still arrive before the first complete restart picture.
        raw.extend(pes(
            high_pid,
            &mut high_cc,
            Some(BASE + 3 * STEP),
            None,
            &trail_bytes,
        ));
        raw.extend(pes(
            PID,
            &mut base_cc,
            Some(BASE + 4 * STEP),
            None,
            &VTM[SECOND..THIRD],
        ));
        let restart = raw.len() / TS_PACKET_LEN;
        raw.extend(pes(
            high_pid,
            &mut high_cc,
            Some(BASE + 6 * STEP),
            None,
            &trail_bytes,
        ));
        raw.extend(pes(
            PID,
            &mut base_cc,
            Some(BASE + 5 * STEP),
            None,
            &idr_bytes,
        ));
        demux
            .push_bytes_traced(&raw[offset..], collect(&mut frames))
            .unwrap();
        demux.finish_eof_traced(collect(&mut frames)).unwrap();
        assert_eq!(frames.len(), 6);
        assert!(
            frames[2..4]
                .iter()
                .all(|df| df.after_discontinuity && df.vvc_config_generation == Some(2))
        );
        assert!(
            frames[4..]
                .iter()
                .all(|df| !df.after_discontinuity && df.vvc_config_generation == Some(3))
        );
        assert!(
            frames[2..]
                .iter()
                .flat_map(|df| &df.packet_seqs)
                .all(|&seq| seq as usize >= restart)
        );
        assert_eq!(frames[3].dts_ticks_rel, 5 * STEP);
        assert_eq!(frames[5].dts_ticks_rel, 6 * STEP);
        assert_eq!(frames[5].physical_pid, pid(high_pid));
        assert_eq!(frames[5].pid, pid(PID));
        assert!(!unit_of(&frames[3].frame).follows(&unit_of(&frames[1].frame).position()));
        assert!(unit_of(&frames[5].frame).follows(&unit_of(&frames[3].frame).position()));
        check_source(&raw, &frames[3], 0);
        check_source(&raw, &frames[5], 0);
        assert!(!demux.take_video_discontinuity());
    }
}

#[test]
fn a_loss_on_the_root_drops_a_subset_with_an_incomplete_header_and_queued_aus() {
    let bytes = pictures();
    let mut cc = 7;
    let mut high_cc = 1;
    let mut before = [
        start(implicit_pair()),
        send(PID, &mut cc, BASE, 0, &bytes[0]),
        send(HIGH, &mut high_cc, BASE, 1, &bytes[1]),
        send(HIGH, &mut high_cc, BASE, 2, &bytes[2]),
    ]
    .concat();
    let header = TsPacket::pack_payload(
        pid(HIGH),
        true,
        high_cc,
        None,
        &[0, 0, 1, stream_id::VIDEO_MIN],
    )
    .unwrap()
    .0;
    before.extend(header.encode_to_bytes().unwrap());
    let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
        strict_eof: true,
        cc_policy: CcDiscontinuityPolicy::Fail,
        ..Default::default()
    });
    let mut frames = vec![];
    demux
        .push_bytes_traced(&before, collect(&mut frames))
        .unwrap();
    assert!(
        !demux
            .pending_vvc_packet_seqs()
            .collect::<Vec<_>>()
            .is_empty()
    );
    let gap = send(PID, &mut 1, BASE, 3, &bytes[3]);
    assert!(matches!(
        demux.push_bytes_traced(&gap, collect(&mut frames)),
        Err(MpegTsAdapterError::ContinuityDiscontinuity { pid: PID, .. })
    ));
    assert_eq!(demux.pending_vvc_packet_seqs().count(), 0);
    assert!(frames.is_empty());
    demux.check_eof_complete().unwrap();
}

#[test]
fn no_implicit_temporal_assignment_or_timestamp_can_be_reused() {
    let bytes = pictures();
    let mut cc = 0;
    let root = send(PID, &mut cc, BASE, 0, &bytes[0]);
    let implicit = start(implicit_pair());
    let ranges = start(declarations(&[(PID, 0, 3), (HIGH, 4, 5)]));
    for (bad, offender) in [
        // The subset minimum is 4. Only enforcing the upper bound would admit TID 3.
        (
            [
                ranges.clone(),
                root.clone(),
                send(HIGH, &mut 0, BASE, 1, &bytes[1]),
            ]
            .concat(),
            HIGH,
        ),
        (
            [
                ranges,
                root.clone(),
                send(PID, &mut cc.clone(), BASE, 2, &bytes[2]),
            ]
            .concat(),
            PID,
        ),
        // Individually possible observations have no joint disjoint partition.
        (
            [
                implicit.clone(),
                root.clone(),
                send(HIGH, &mut 0, BASE, 1, &bytes[1]),
                send(PID, &mut cc.clone(), BASE, 2, &bytes[2]),
            ]
            .concat(),
            PID,
        ),
        (
            [
                implicit.clone(),
                root.clone(),
                pes(HIGH, &mut 0, None, None, &bytes[1]),
            ]
            .concat(),
            HIGH,
        ),
        (
            [
                implicit.clone(),
                root.clone(),
                send(HIGH, &mut 0, BASE, 1, &[&bytes[1][..], &bytes[2]].concat()),
            ]
            .concat(),
            HIGH,
        ),
        (
            [
                implicit.clone(),
                root.clone(),
                pes(HIGH, &mut 0, Some(BASE + STEP), Some(BASE), &bytes[1]),
            ]
            .concat(),
            HIGH,
        ),
        (
            [implicit, root, send(PID, &mut cc, BASE, 0, &bytes[0])].concat(),
            PID,
        ),
    ] {
        let err = trace(&bad, 13, Default::default()).unwrap_err();
        assert!(
            matches!(err, MpegTsAdapterError::UnsupportedVvc { pid: p, .. } if p == offender),
            "{err}"
        );
    }
}

#[test]
fn late_subset_after_a_proven_clock_boundary_is_rejected() {
    let bytes = pictures();
    let mut cc = 0;
    let input = [
        start(implicit_pair()),
        send(PID, &mut cc, BASE, 0, &bytes[0]),
        send(PID, &mut cc, BASE, 1, &bytes[1]),
        clock_packet(PID, BASE),
    ]
    .concat();
    let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
    let mut frames = vec![];
    demux
        .push_bytes_traced(&input, collect(&mut frames))
        .unwrap();
    assert_eq!(frames.len(), 2);
    let late = pes(HIGH, &mut 1, Some(BASE + 10), Some(BASE - 1), &bytes[2]);
    assert!(matches!(
        demux.push_bytes_traced(&late, collect(&mut frames)),
        Err(MpegTsAdapterError::UnsupportedVvc { pid: HIGH, .. })
    ));
    assert_eq!(frames.len(), 2);
    assert_eq!(demux.pending_vvc_packet_seqs().count(), 0);
}

#[test]
fn low_delay_hrd_does_not_allow_a_pcr_to_stand_in_for_an_absent_head() {
    // codec-vvc's single NAL CPB, low_delay_hrd_flag = 1 reference vector.
    let first = timed_vtm_picture(30_000, &[0x80, 0x09, 0xc2]);
    let mut cc = 0;
    let raw = [
        start(implicit_pair()),
        pes(PID, &mut cc, Some(BASE), None, &first),
        pes(PID, &mut cc, Some(BASE + STEP), None, &VTM[SECOND..THIRD]),
    ]
    .concat();
    let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
    let mut frames = vec![];
    demux.push_bytes_traced(&raw, collect(&mut frames)).unwrap();
    let retained = demux.pending_vvc_packet_seqs().collect::<Vec<_>>();
    for ticks in [BASE, BASE + STEP, BASE + 3 * STEP] {
        demux
            .push_bytes_traced(&clock_packet(PID, ticks), collect(&mut frames))
            .unwrap();
        assert!(frames.is_empty());
        assert_eq!(demux.pending_vvc_dts_ns(), Some(0));
        assert_eq!(
            retained,
            demux.pending_vvc_packet_seqs().collect::<Vec<_>>()
        );
    }
    demux.finish_eof_traced(collect(&mut frames)).unwrap();
    assert_eq!(frames.len(), 3);
    let idr = unit_of(&frames[1].frame);
    assert_eq!(
        idr.config()
            .sequence()
            .timing_hrd
            .as_ref()
            .unwrap()
            .sublayers[0]
            .low_delay_hrd_flag,
        Some(true)
    );
    assert!(unit_of(&frames[2].frame).follows(&idr.position()));
    check_source(&raw, &frames[1], 0);
}

#[test]
fn a_lone_clock_candidate_still_needs_a_complete_timed_picture_and_a_deadline() {
    let low_delay = timed_vtm_picture(30_000, &[0x80, 0x09, 0xc2]);
    let idr = &VTM[..SECOND];
    let annex_b = VvcAnnexB::decode_exact(idr).unwrap();
    let slice = annex_b
        .units()
        .iter()
        .find(|n| n.nal.header().nal_unit_type.is_vcl())
        .unwrap();
    let cut = slice.nal_range.start + codec_vvc::VvcNaluHeader::LEN;
    for prefix in [tables(), start(implicit_pair())] {
        for (data, expected) in [
            (pes(PID, &mut 0, Some(BASE), None, &low_delay), Some(0)),
            (pes(PID, &mut 0, None, None, idr), None),
            (
                encode_video_pes_packets(PID, &mut 0, BASE, None, idr),
                Some(0),
            ),
            (pes(PID, &mut 0, Some(BASE), None, &idr[..cut]), Some(0)),
        ] {
            let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
            demux.set_origin_ticks(BASE.into());
            let raw = [prefix.clone(), data].concat();
            let mut frames = vec![];
            demux.push_bytes_traced(&raw, collect(&mut frames)).unwrap();
            let pending = demux.pending_vvc_packet_seqs().collect::<Vec<_>>();
            let buffered = demux.total_buffered_bytes();
            assert!(!pending.is_empty());
            for stamp in [BASE, BASE + STEP] {
                let pcr = clock_packet(PID, stamp);
                demux.push_bytes_traced(&pcr, collect(&mut frames)).unwrap();
                demux.finish_segment_traced(collect(&mut frames)).unwrap();
                assert!(frames.is_empty());
                assert_eq!(demux.pending_vvc_dts_ns(), expected);
                assert_eq!(demux.total_buffered_bytes(), buffered);
                assert_eq!(demux.pending_vvc_packet_seqs().collect::<Vec<_>>(), pending);
            }
            demux.reset_timeline();
            assert_eq!(demux.pending_vvc_dts_ns(), None);
            assert_eq!(demux.pending_vvc_packet_seqs().next(), None);
        }
    }
}

fn open_header(pts: Option<u64>, dts: Option<u64>) -> PesHeader {
    let mut header = PesHeader::with_timestamps(
        stream_id::VIDEO_MIN,
        0,
        pts.map(Timestamp33::new_masked),
        dts.map(Timestamp33::new_masked),
        false,
    )
    .unwrap();
    header.pes_packet_length = 0;
    header
}

fn ts_fragment(cc: &mut u8, pusi: bool, data: &[u8]) -> Vec<u8> {
    packetize_bytes(pid(PID), cc, pusi, None, data)
        .unwrap()
        .concat()
}

// The first IDR has established the clock and configuration. A failed
// trial of the next PES must preserve every source, even across segments.
fn check_deferred_pes(
    raw: &mut Vec<u8>,
    timed: bool,
) -> (MpegTsStreamDemuxEngine, Vec<DemuxedFrame>) {
    let mut reader = MpegTsStreamDemuxEngine::new(Default::default());
    let mut frames = vec![];
    reader.push_bytes_traced(raw, collect(&mut frames)).unwrap();
    let ids = reader.pending_vvc_packet_seqs().collect::<Vec<_>>();
    let buffered = reader.total_buffered_bytes();
    let pending = timed.then(|| ticks_to_ns_u64(STEP.into()).unwrap());
    assert!(!ids.is_empty());
    for ticks in [BASE + STEP, BASE + 2 * STEP] {
        let clock = clock_packet(PID, ticks);
        raw.extend(&clock);
        reader
            .push_bytes_traced(&clock, collect(&mut frames))
            .unwrap();
        reader.finish_segment_traced(collect(&mut frames)).unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(reader.pending_vvc_dts_ns(), pending);
        assert_eq!(reader.total_buffered_bytes(), buffered);
        assert!(reader.pending_vvc_packet_seqs().eq(ids.iter().copied()));
    }
    (reader, frames)
}

#[test]
fn unbounded_clock_probe_retains_split_headers_payload_and_the_original_timestamp() {
    let picture = &VTM[SECOND..THIRD];
    let parsed = VvcAnnexB::decode_exact(picture).unwrap();
    let slice = parsed
        .units()
        .iter()
        .find(|u| u.nal.header().nal_unit_type.is_vcl())
        .unwrap();
    let header = open_header(Some(BASE + 2 * STEP), Some(BASE + STEP));
    let h = header.encoded_len();
    let body = [&header.encode_to_bytes().unwrap()[..], picture].concat();
    let cut_vcl = h + slice.nal_range.start + codec_vvc::VvcNaluHeader::LEN;
    for prefix in [tables(), start(implicit_pair())] {
        for cut in (1..=h + 6).chain([cut_vcl]) {
            let mut cc = 0;
            let mut raw = [
                prefix.clone(),
                pes(PID, &mut cc, Some(BASE), None, &VTM[..SECOND]),
                clock_packet(PID, BASE),
            ]
            .concat();
            let first_seq = (raw.len() / TS_PACKET_LEN) as u64;
            raw.extend(ts_fragment(&mut cc, true, &body[..cut]));
            let (mut reader, mut frames) = check_deferred_pes(&mut raw, cut >= h);
            assert!(reader.pending_vvc_packet_seqs().eq([first_seq]));
            let split = raw.len();
            let next_seq = (split / TS_PACKET_LEN) as u64;
            raw.extend(ts_fragment(&mut cc, false, &body[cut..]));
            raw.extend(pes(
                PID,
                &mut cc,
                Some(BASE + 3 * STEP),
                None,
                &VTM[THIRD..],
            ));
            reader
                .push_bytes_traced(&raw[split..], collect(&mut frames))
                .unwrap();
            reader.finish_eof_traced(collect(&mut frames)).unwrap();
            assert_eq!(frames.len(), 4);
            let frame = &frames[2];
            assert_eq!((frame.dts_ticks_rel, frame.pts_ticks_rel), (STEP, 2 * STEP));
            assert_eq!(frame.packet_seqs.as_slice(), [first_seq, next_seq]);
            assert_eq!(frame.vvc_source.as_ref().unwrap().pes[0].header, header);
            assert_eq!(gather(&raw, &frame.framed_slices), picture);
            check_source(&raw, frame, 0);
            check_source(&raw, &frames[3], 0);
            assert_eq!(reader.total_buffered_bytes(), 0);
        }
    }
}

#[test]
fn an_open_pes_with_low_delay_or_a_split_eob_keeps_its_legal_continuation() {
    let low_delay = timed_vtm_picture(30_000, &[0x80, 0x09, 0xc2]);
    for cut in 0..EOB.len() {
        let (head, continuation) = if cut == 0 {
            (low_delay.clone(), EOS)
        } else {
            (
                [&VTM[SECOND..THIRD], EOS, &EOB[..cut]].concat(),
                &EOB[cut..],
            )
        };
        for new_pes in [false, true] {
            let mut cc = 0;
            let mut raw = [
                tables(),
                pes(PID, &mut cc, Some(BASE), None, &VTM[..SECOND]),
                clock_packet(PID, BASE),
                encode_video_pes_packets(PID, &mut cc, BASE + STEP, None, &head),
            ]
            .concat();
            let (mut reader, mut frames) = check_deferred_pes(&mut raw, true);
            assert_eq!(reader.total_buffered_bytes(), head.len());
            let tail = if new_pes {
                pes(PID, &mut cc, None, None, continuation)
            } else {
                ts_fragment(&mut cc, false, continuation)
            };
            raw.extend(&tail);
            reader
                .push_bytes_traced(&tail, collect(&mut frames))
                .unwrap();
            reader.finish_eof_traced(collect(&mut frames)).unwrap();
            assert_eq!(videos(&frames).len(), 2);
            let frame = frames.last().unwrap();
            assert_eq!(frame.dts_ticks_rel, STEP);
            assert_eq!(
                frame.vvc_source.as_ref().unwrap().pes.len(),
                1 + usize::from(new_pes)
            );
            assert_eq!(
                gather(&raw, &frame.framed_slices),
                [&head[..], continuation].concat()
            );
            check_source(&raw, frame, 0);
        }
    }
}

#[test]
fn two_unbounded_pes_need_a_confirmed_next_aud_and_each_own_deadline() {
    for prefix in [tables(), start(implicit_pair())] {
        for cut in 1..=5 {
            let mut cc = 0;
            let mut raw = [
                prefix.clone(),
                encode_video_pes_packets(PID, &mut cc, BASE, None, &VTM[..SECOND]),
                encode_video_pes_packets(
                    PID,
                    &mut cc,
                    BASE + STEP,
                    None,
                    &VTM[SECOND..SECOND + cut],
                ),
                clock_packet(PID, BASE),
            ]
            .concat();
            let mut reader = MpegTsStreamDemuxEngine::new(Default::default());
            let mut frames = vec![];
            reader
                .push_bytes_traced(&raw, collect(&mut frames))
                .unwrap();
            reader.finish_segment_traced(collect(&mut frames)).unwrap();
            assert!(frames.is_empty());
            assert!(reader.pending_vvc_packet_seqs().eq(2..6));
            let rest = ts_fragment(&mut cc, false, &VTM[SECOND + cut..THIRD]);
            raw.extend(&rest);
            reader
                .push_bytes_traced(&rest, collect(&mut frames))
                .unwrap();
            for (ticks, count) in [(BASE + STEP - 1, 1), (BASE + STEP, 2)] {
                let clock = clock_packet(PID, ticks);
                raw.extend(&clock);
                reader
                    .push_bytes_traced(&clock, collect(&mut frames))
                    .unwrap();
                assert_eq!(videos(&frames).len(), count);
            }
            assert_eq!(frames[1].packet_seqs.as_slice(), [2, 3, 4]);
            assert_eq!(frames[2].packet_seqs.as_slice(), [5, 7]);
            assert_eq!(reader.total_buffered_bytes(), 0);
            for frame in videos(&frames) {
                check_source(&raw, frame, 0);
            }
        }
    }
}

#[test]
fn an_open_subset_cannot_release_a_queued_base_before_its_deadline() {
    let bytes = pictures();
    let mut cc = 0;
    let mut raw = [
        start(declarations(&[(PID, 0, 4), (HIGH, 5, 5)])),
        send(PID, &mut cc, BASE, 0, &bytes[0]),
        clock_packet(PID, BASE),
        send(PID, &mut cc, BASE, 1, &bytes[1]),
        send(PID, &mut cc, BASE, 2, &bytes[2]),
        encode_video_pes_packets(HIGH, &mut 0, BASE, Some(BASE + 3 * STEP), &bytes[3]),
        clock_packet(PID, BASE + STEP - 1),
    ]
    .concat();
    let mut reader = MpegTsStreamDemuxEngine::new(Default::default());
    let mut frames = vec![];
    reader
        .push_bytes_traced(&raw, collect(&mut frames))
        .unwrap();
    for i in 1..=3 {
        assert_eq!(videos(&frames).len(), i);
        assert_eq!(
            reader.pending_vvc_dts_ns(),
            Some(ticks_to_ns_u64(i as i128 * i128::from(STEP)).unwrap())
        );
        let clock = clock_packet(PID, BASE + i as u64 * STEP);
        raw.extend(&clock);
        reader
            .push_bytes_traced(&clock, collect(&mut frames))
            .unwrap();
    }
    assert_eq!(videos(&frames).len(), 4);
    assert_eq!(frames.last().unwrap().physical_pid, pid(HIGH));
    assert_eq!(reader.pending_vvc_packet_seqs().next(), None);
    reader.finish_eof_traced(collect(&mut frames)).unwrap();
    for (i, frame) in videos(&frames).iter().enumerate() {
        assert_eq!(frame.dts_ticks_rel, i as u64 * STEP);
        assert_eq!(gather(&raw, &frame.framed_slices), bytes[i]);
        check_source(&raw, frame, 0);
    }
}

#[test]
fn damaged_untimed_and_multi_picture_open_pes_wait_for_a_real_boundary() {
    let picture = &VTM[SECOND..THIRD];
    let mut damaged = picture.to_vec();
    damaged[4] |= 0x80;
    let next = [picture, &VTM[THIRD..THIRD + 5]].concat();
    for (timed, data, delivered) in [
        (false, picture, 1),
        (true, &damaged, 1),
        (true, &picture[7..], 1),
        (true, &next, 1),
        // One timestamp can cover only the first of the two pictures.
        (true, &VTM[SECOND..], 2),
    ] {
        let header = open_header(timed.then_some(BASE + STEP), None);
        let body = [&header.encode_to_bytes().unwrap()[..], data].concat();
        let mut cc = 0;
        let mut raw = [
            tables(),
            pes(PID, &mut cc, Some(BASE), None, &VTM[..SECOND]),
            clock_packet(PID, BASE),
            ts_fragment(&mut cc, true, &body),
        ]
        .concat();
        let (mut reader, mut frames) = check_deferred_pes(&mut raw, timed);
        assert_eq!(reader.total_buffered_bytes(), data.len());
        assert!(matches!(
            reader.finish_eof_traced(collect(&mut frames)),
            Err(MpegTsAdapterError::UnsupportedVvc { .. }
                | MpegTsAdapterError::DecodeVideoAccessUnit(_))
        ));
        assert_eq!(videos(&frames).len(), delivered);
        for frame in videos(&frames) {
            check_source(&raw, frame, 0);
        }
        assert_eq!(reader.pending_vvc_packet_seqs().next(), None);
    }
}

#[test]
fn unbounded_clock_probe_charges_the_entire_pes_and_header_packets() {
    let header = open_header(Some(BASE + STEP), None);
    let bytes = header.encode_to_bytes().unwrap();
    for (size, max_packets) in [(SECOND, 4), (SECOND + 1, 4), (SECOND, 3)] {
        let config = MpegTsDemuxConfig {
            max_pes_bytes: SECOND,
            max_pes_packets: max_packets,
            ..Default::default()
        };
        let mut picture = VTM[SECOND..THIRD].to_vec();
        picture.resize(size, 0);
        let mut cc = 0;
        let raw = [
            tables(),
            pes(PID, &mut cc, Some(BASE), None, &VTM[..SECOND]),
            clock_packet(PID, BASE),
            ts_fragment(&mut cc, true, &bytes[..5]),
            ts_fragment(&mut cc, false, &[&bytes[5..], &picture].concat()),
            clock_packet(PID, BASE + STEP),
        ]
        .concat();
        let mut reader = MpegTsStreamDemuxEngine::new(config);
        let mut frames = vec![];
        let result = reader.push_bytes_traced(&raw, collect(&mut frames));
        if size > SECOND {
            assert!(
                matches!(result, Err(MpegTsAdapterError::PesByteBudgetExceeded { pid: PID, bytes, .. }) if bytes == size)
            );
        } else if max_packets < 4 {
            assert!(matches!(
                result,
                Err(MpegTsAdapterError::PesPacketBudgetExceeded {
                    pid: PID,
                    packets: 4,
                    ..
                })
            ));
        } else {
            result.unwrap();
            let frame = &frames[2];
            assert_eq!(&frame.packet_seqs[..], &[6, 7, 8, 9]);
            assert_eq!(
                frame.vvc_source.as_ref().unwrap().pes[0]
                    .header_slices
                    .len(),
                2
            );
            assert_eq!(gather(&raw, &frame.framed_slices), picture);
            check_source(&raw, frame, 0);
        }
        assert_eq!(
            frames.len(),
            2 + usize::from(size == SECOND && max_packets == 4)
        );
        assert_eq!(reader.pending_vvc_packet_seqs().next(), None);
    }
}

#[test]
fn a_clock_delimited_pes_requires_a_fresh_pusi_and_recovers_at_a_timed_aud() {
    for extra in [None, Some(EOS), Some(&VTM[THIRD..])] {
        let mut cc = 0;
        let mut raw = [
            tables(),
            pes(PID, &mut cc, Some(BASE), None, &VTM[..SECOND]),
            clock_packet(PID, BASE),
            encode_video_pes_packets(PID, &mut cc, BASE + STEP, None, &VTM[SECOND..THIRD]),
            clock_packet(MID, BASE + STEP),
            clock_packet(PID, BASE + STEP - 1),
        ]
        .concat();
        let mut reader = MpegTsStreamDemuxEngine::new(Default::default());
        let mut frames = vec![];
        reader
            .push_bytes_traced(&raw, collect(&mut frames))
            .unwrap();
        reader.finish_segment_traced(collect(&mut frames)).unwrap();
        assert_eq!(frames.len(), 2);
        let pending = reader.pending_vvc_packet_seqs().collect::<Vec<_>>();
        for stamp in [BASE + STEP, BASE + STEP + 1] {
            let clock = clock_packet(PID, stamp);
            raw.extend(&clock);
            reader
                .push_bytes_traced(&clock, collect(&mut frames))
                .unwrap();
            assert_eq!(frames.len(), 3);
            assert_eq!(frames[2].packet_seqs.as_slice(), pending);
            assert_eq!(reader.pending_vvc_dts_ns(), None);
            assert_eq!(reader.pending_vvc_packet_seqs().next(), None);
            assert_eq!(reader.total_buffered_bytes(), 0);
        }
        check_source(&raw, &frames[2], 0);
        if let Some(bytes) = extra {
            let late = ts_fragment(&mut cc, false, bytes);
            raw.extend(&late);
            assert!(matches!(
                reader.push_bytes_traced(&late, collect(&mut frames)),
                Err(MpegTsAdapterError::UnsupportedVvc { pid: PID, .. })
            ));
            assert_eq!(frames.len(), 3);
        }
        let offset = raw.len();
        if extra.is_some() {
            // Recovery skips the damaged tail but keeps the first two
            // bytes of the timed AUD across the next PUSI.
            raw.extend(pes(
                PID,
                &mut cc,
                Some(BASE + 2 * STEP),
                None,
                &[0x55, 0, 0],
            ));
            raw.extend(pes(PID, &mut cc, None, None, &VTM[2..SECOND]));
        } else {
            raw.extend(pes(
                PID,
                &mut cc,
                Some(BASE + 2 * STEP),
                None,
                &VTM[THIRD..],
            ));
        }
        reader
            .push_bytes_traced(&raw[offset..], collect(&mut frames))
            .unwrap();
        reader.finish_eof_traced(collect(&mut frames)).unwrap();
        assert_eq!(videos(&frames).len(), 3);
        let last = frames.last().unwrap();
        assert_eq!(last.after_discontinuity, extra.is_some());
        assert_eq!(last.dts_ticks_rel, 2 * STEP);
        if extra.is_some() {
            assert_eq!(last.vvc_source.as_ref().unwrap().pes[0].pes_range, 1..3);
        }
        check_source(&raw, last, 0);
    }
}

#[test]
fn closing_an_unbounded_pes_at_pusi_does_not_discard_the_following_suffix() {
    for prefix in [tables(), start(implicit_pair())] {
        let mut cc = 0;
        let mut raw = [
            prefix,
            encode_video_pes_packets(PID, &mut cc, BASE, None, &VTM[..SECOND]),
            clock_packet(PID, BASE + 1),
        ]
        .concat();
        let split = raw.len();
        raw.extend(pes(PID, &mut cc, None, None, EOS));
        let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
        let mut frames = vec![];
        demux
            .push_bytes_traced(&raw[..split], collect(&mut frames))
            .unwrap();
        assert!(frames.is_empty());
        assert!(demux.pending_vvc_packet_seqs().next().is_some());
        // The new PUSI first hands the previous, unbounded PES to the
        // assembler. Its apparent end cannot consume the still unseen EOS.
        demux
            .push_bytes_traced(&raw[split..], collect(&mut frames))
            .unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[1].vvc_source.as_ref().unwrap().pes.len(), 2);
        assert_eq!(
            gather(&raw, &frames[1].framed_slices),
            [&VTM[..SECOND], EOS].concat()
        );
        check_source(&raw, &frames[1], 0);
        demux.finish_eof_traced(collect(&mut frames)).unwrap();
        assert_eq!(frames.len(), 2);
    }
}

#[test]
fn subset_pps_may_repeat_a_base_slot_but_cannot_supply_a_new_active_value() {
    use codec_vvc::{VvcNalUnit, VvcNaluHeader, VvcTemporalIdPlus1};

    let [idr, trail] = tid1_prefix_aps_units();
    let pps = idr.config().pps();
    let header = VvcNaluHeader {
        nuh_temporal_id_plus1: VvcTemporalIdPlus1::TID1,
        ..pps.header()
    };
    for change in [false, true] {
        let mut payload = pps.payload().to_vec();
        if change {
            // VTM pps_init_qp_minus26 occupies NAL bits 75..86. Changing
            // +16 to +17 leaves the slice-header grammar unchanged.
            payload[8] ^= 0x08;
        }
        let copy = VvcNalUnit::try_new(header, payload.into()).unwrap();
        let mut units = trail.clone().into_nals();
        units.insert(1, copy);
        // A valid H.266 picture in both cases. Only the PID of the active
        // PPS distinguishes the invalid H.222.0 case.
        VvcAccessUnit::try_new(Some(idr.config().clone()), units.clone()).unwrap();
        let mut other = Vec::new();
        for nal in units {
            other.extend_from_slice(&[0, 0, 0, 1]);
            other.extend(nal.encode_to_bytes().unwrap());
        }
        let raw = [
            start(implicit_pair()),
            pes(PID, &mut 0, Some(BASE), None, &body(&idr)),
            pes(HIGH, &mut 0, Some(BASE + STEP), None, &other),
        ]
        .concat();
        let result = trace(&raw, 13, Default::default());
        if change {
            let err = result.unwrap_err();
            assert!(
                matches!(err, MpegTsAdapterError::UnsupportedVvc { pid: HIGH, reason } if reason.contains("picture parameter set")),
                "{err}"
            );
        } else {
            let frames = result.unwrap();
            assert_eq!(frames.len(), 4);
            check_source(&raw, &frames[3], 0);
        }
    }
}

#[test]
fn clock_bound_survives_late_delimitation_but_not_a_pcr_pid_change() {
    for switch in [false, true] {
        let mut cc = 0;
        let mut raw = [
            start(implicit_pair()),
            pes(PID, &mut cc, Some(BASE), None, &VTM[..SECOND]),
            // The unresolved prefix keeps the first picture pending
            // even after its deadline. Only the next PES proves an AUD.
            pes(
                PID,
                &mut cc,
                Some(BASE + STEP),
                None,
                &VTM[SECOND..SECOND + 2],
            ),
            clock_packet(PID, BASE),
        ]
        .concat();
        if switch {
            let next = PmtSection::new(1, 1, pid(MID), vec![], implicit_pair()).unwrap();
            raw.extend(wrap_psi_packet(
                pid(DEFAULT_PMT_PID),
                1,
                &next.encode_to_bytes().unwrap(),
            ));
        }
        raw.extend(pes(PID, &mut cc, None, None, &VTM[SECOND + 2..THIRD]));
        let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
        let mut frames = vec![];
        demux.push_bytes_traced(&raw, collect(&mut frames)).unwrap();
        if switch {
            assert!(frames.is_empty());
            demux
                .push_bytes_traced(&clock_packet(MID, BASE + 1), collect(&mut frames))
                .unwrap();
        }
        assert_eq!(frames.len(), 2);
        assert!(!frames[1].after_discontinuity);
        check_source(&raw, &frames[1], 0);
        demux.finish_eof_traced(collect(&mut frames)).unwrap();
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[2].vvc_config_generation, Some(1));
    }
}

const EOB: &[u8] = &[0, 0, 1, 0, 0xb1];

fn replace_subset(cc: u8) -> Vec<u8> {
    let mut replacement = implicit_pair();
    replacement[1].elementary_pid = pid(MID);
    update(replacement, 1, cc)
}

fn videos(frames: &[DemuxedFrame]) -> Vec<&DemuxedFrame> {
    frames.iter().filter(|df| df.vvc_source.is_some()).collect()
}

#[test]
fn subset_tei_counts_once_and_keeps_the_recovered_root_idr() {
    let [idr, trail] = tid1_prefix_aps_units();
    let (mut root, mut high) = (1, 4);
    let mut raw = [
        start(implicit_pair()),
        pes(PID, &mut root, Some(BASE), None, &body(&idr)),
        pes(HIGH, &mut high, Some(BASE + STEP), None, &body(&trail)),
    ]
    .concat();
    let damaged_seq = raw.len() / TS_PACKET_LEN;
    let mut damaged = pes(HIGH, &mut high, Some(BASE + 2 * STEP), None, &[1, 2, 3]);
    assert_eq!(damaged.len(), TS_PACKET_LEN);
    damaged[1] |= 0x80;
    raw.extend(damaged);
    raw.extend(pes(
        PID,
        &mut root,
        Some(BASE + 3 * STEP),
        None,
        &body(&idr),
    ));
    let split = raw.len();
    raw.extend(pes(
        HIGH,
        &mut high,
        Some(BASE + 4 * STEP),
        None,
        &body(&trail),
    ));

    let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
    let mut frames = vec![];
    demux
        .push_bytes_traced(&raw[..split], collect(&mut frames))
        .unwrap();
    assert_eq!(demux.cc_discontinuities(), 1);
    let recovered = demux.pending_vvc_packet_seqs().collect::<Vec<_>>();
    assert_eq!(
        recovered,
        ((damaged_seq + 1) as u64..(split / TS_PACKET_LEN) as u64).collect::<Vec<_>>()
    );
    let mut extra_gap = false;
    demux
        .push_bytes_traced(&raw[split..], |event| match event {
            DemuxTraceEvent::Packet(p) => extra_gap |= p.discontinuity,
            DemuxTraceEvent::Frame(df) => frames.push(*df),
            _ => (),
        })
        .unwrap();
    let retained = demux.pending_vvc_packet_seqs().collect::<Vec<_>>();
    demux.finish_eof_traced(collect(&mut frames)).unwrap();
    let pics = videos(&frames);
    assert_eq!(
        (demux.cc_discontinuities(), pics.len()),
        (1, 2),
        "pending {retained:?}"
    );
    assert!(!extra_gap);
    assert!(retained.starts_with(&recovered));
    assert_eq!(pics[0].packet_seqs.as_slice(), recovered);
    for (index, df) in pics.iter().enumerate() {
        assert_eq!(df.dts_ticks_rel, (index as u64 + 3) * STEP);
        assert_eq!(df.physical_pid, pid([PID, HIGH][index]));
        assert_eq!(df.after_discontinuity, index == 0);
        check_source(&raw, df, 0);
    }
}

#[test]
fn pmt_change_drains_the_old_temporal_group_through_eob_before_publishing_new_pids() {
    let [idr, trail] = tid1_prefix_aps_units();
    let (mut root, mut high) = (1, 4);
    let mut raw = [
        start(implicit_pair()),
        pes(PID, &mut root, Some(BASE), None, &body(&idr)),
        pes(HIGH, &mut high, Some(BASE + STEP), None, &body(&trail)),
        pes(
            PID,
            &mut root,
            Some(BASE + 2 * STEP),
            None,
            &[body(&idr), EOB.to_vec()].concat(),
        ),
    ]
    .concat();
    let reference = trace(&raw, 107, Default::default()).unwrap();
    assert_eq!(videos(&reference).len(), 3);
    let change_seq = raw.len() / TS_PACKET_LEN;
    raw.extend(replace_subset(1));
    raw.extend(pes(
        PID,
        &mut root,
        Some(BASE + 3 * STEP),
        None,
        &body(&idr),
    ));
    raw.extend(pes(MID, &mut 5, Some(BASE + 4 * STEP), None, &body(&trail)));
    let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
    let mut frames = vec![];
    let mut old_count = None;
    for part in raw.chunks(37) {
        demux
            .push_bytes_traced(part, |event| match event {
                DemuxTraceEvent::Frame(df) => frames.push(*df),
                DemuxTraceEvent::Psi(mpegts_adapter::PsiEvent::Pmt { section, .. })
                    if section.version_number == 1 =>
                {
                    old_count = Some(frames.len())
                }
                _ => (),
            })
            .unwrap();
    }
    demux.finish_eof_traced(collect(&mut frames)).unwrap();
    let pics = videos(&frames);
    assert_eq!(
        pics.iter().map(|df| df.dts_ticks_rel).collect::<Vec<_>>(),
        [0, STEP, 2 * STEP, 3 * STEP, 4 * STEP]
    );
    assert_eq!(old_count, Some(reference.len()));
    for (df, expected) in frames.iter().zip(&reference) {
        assert_eq!(df.physical_pid, expected.physical_pid);
        assert_eq!(df.vvc_config_generation, expected.vvc_config_generation);
        assert_eq!(df.packet_seqs, expected.packet_seqs);
        assert_eq!(df.vvc_source, expected.vvc_source);
        assert!(!df.after_discontinuity);
    }
    for (i, df) in pics.iter().enumerate() {
        assert_eq!(df.pid, pid(PID));
        assert_eq!(df.physical_pid, pid([PID, HIGH, PID, PID, MID][i]));
        assert_eq!(df.after_discontinuity, i == 3);
        assert!(df.packet_seqs.iter().all(|&seq| if i < 3 {
            seq < change_seq as u64
        } else {
            seq > change_seq as u64
        }));
        check_source(&raw, df, 0);
    }
    assert_eq!(
        pics[3].vvc_config_generation.unwrap(),
        pics[2].vvc_config_generation.unwrap() + 1
    );
    assert!(!unit_of(&pics[3].frame).follows(&unit_of(&pics[2].frame).position()));
    assert_eq!(demux.pending_vvc_packet_seqs().next(), None);
}

const EOS: &[u8] = &[0, 0, 1, 0, 0xa9];

#[test]
fn timeline_end_uses_the_last_eob_in_decoding_order_even_if_already_queued() {
    let [idr, trail] = tid1_prefix_aps_units();
    let mut cc = 14;
    let raw = [
        start(implicit_pair()),
        pes(PID, &mut cc, Some(BASE), None, &body(&idr)),
        // This EOB arrives before the earlier enhancement AU.
        pes(
            PID,
            &mut cc,
            Some(BASE + 2 * STEP),
            None,
            &[body(&idr), EOB.to_vec()].concat(),
        ),
        pes(HIGH, &mut 5, Some(BASE + STEP), None, &body(&trail)),
    ]
    .concat();
    let reference = trace(&raw, 31, Default::default()).unwrap();
    for segment in [false, true] {
        let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
        let mut frames = vec![];
        demux.push_bytes_traced(&raw, collect(&mut frames)).unwrap();
        if segment {
            demux.finish_segment_traced(collect(&mut frames)).unwrap();
        }
        demux.finish_timeline_traced(collect(&mut frames)).unwrap();
        assert_eq!(demux.pending_vvc_packet_seqs().next(), None);
        assert_eq!(frames.len(), reference.len());
        for (df, expected) in frames.iter().zip(&reference) {
            assert_eq!(df.dts_ticks_rel, expected.dts_ticks_rel);
            assert_eq!(df.vvc_config_generation, expected.vvc_config_generation);
            assert_eq!(df.vvc_source, expected.vvc_source);
            assert_eq!(df.packet_seqs, expected.packet_seqs);
        }
        demux.reset_timeline();
        demux.finish_eof_traced(collect(&mut frames)).unwrap();
        assert_eq!(videos(&frames).len(), 3);
    }
}

#[test]
fn pmt_replacement_needs_a_complete_last_eob_and_no_partial_pes_on_any_pid() {
    let [idr, trail] = tid1_prefix_aps_units();
    let base = body(&idr);
    let high = pes(HIGH, &mut 2, Some(BASE + STEP), None, &body(&trail));
    let partial =
        TsPacket::pack_payload(pid(HIGH), true, 2, None, &[0, 0, 1, stream_id::VIDEO_MIN])
            .unwrap()
            .0
            .encode_to_bytes()
            .unwrap();
    let unbounded = encode_video_pes_packets(HIGH, &mut 0, BASE + STEP, None, &body(&trail));
    for (terminal, sibling) in [
        (&[][..], &[][..]),
        (EOS, &[]),
        (&EOB[..4], &[]),
        (&[0, 0, 1, 0, 0xb1, 1], &[]),
        (EOB, &partial[..]),
        (EOB, &unbounded),
        (EOB, &high),
    ] {
        let raw = [
            start(implicit_pair()),
            pes(
                PID,
                &mut 1,
                Some(BASE),
                None,
                &[&base[..], terminal].concat(),
            ),
            sibling.to_vec(),
            replace_subset(1),
        ]
        .concat();
        let frames = trace(&raw, 113, Default::default()).unwrap();
        assert!(
            frames.is_empty(),
            "terminal {terminal:?}, sibling length {}",
            sibling.len()
        );
    }
}

#[test]
fn invalid_replacement_does_not_retire_or_flush_the_previous_mapping() {
    let [idr, _] = tid1_prefix_aps_units();
    let mut raw = [
        start(implicit_pair()),
        pes(
            PID,
            &mut 1,
            Some(BASE),
            None,
            &[body(&idr), EOB.to_vec()].concat(),
        ),
        // No clock proof yet. Only a valid replacement may end the mapping.
        clock_packet(PID, BASE - 1),
    ]
    .concat();
    let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
    let mut frames = vec![];
    demux.push_bytes_traced(&raw, collect(&mut frames)).unwrap();
    let pending = demux.pending_vvc_packet_seqs().collect::<Vec<_>>();
    assert!(!pending.is_empty());
    let invalid = update(vec![stream(HIGH, stream_type::VVC_TEMPORAL_SUBSET)], 1, 1);
    raw.extend(&invalid);
    assert!(matches!(
        demux.push_bytes_traced(&invalid, collect(&mut frames)),
        Err(MpegTsAdapterError::UnsupportedVvc { .. })
    ));
    assert!(frames.is_empty());
    assert_eq!(demux.pending_vvc_packet_seqs().collect::<Vec<_>>(), pending);
    demux
        .push_bytes_traced(&replace_subset(2), collect(&mut frames))
        .unwrap();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[1].packet_seqs.as_slice(), pending);
    check_source(&raw, &frames[1], 0);
    assert_eq!(demux.pending_vvc_packet_seqs().next(), None);
}

#[test]
fn descriptor_reordering_preserves_the_group_but_multiplicity_changes_retire_it() {
    let [idr, trail] = tid1_prefix_aps_units();
    let idr = body(&idr);
    let mut decl = declarations(&[(PID, 0, 0), (HIGH, 1, 1)]);
    let a = TsDescriptor::registration(*b"TEST");
    let b = TsDescriptor::registration(*b"NEXT");
    decl[1].descriptors.extend([a.clone(), a, b.clone()]);
    for changed in [false, true] {
        let mut replacement = decl.clone();
        if changed {
            // Same length and set, different multiplicity.
            let index = replacement[1].descriptors.len() - 2;
            replacement[1].descriptors[index] = b.clone();
        }
        replacement[1].descriptors.reverse();
        let mut cc = 1;
        let raw = [
            start(decl.clone()),
            pes(PID, &mut cc, Some(BASE), None, &idr[..64]),
            update(replacement, 1, 1),
            pes(PID, &mut cc, None, None, &idr[64..]),
            pes(HIGH, &mut 4, Some(BASE + STEP), None, &body(&trail)),
        ]
        .concat();
        let frames = trace(&raw, 67, Default::default()).unwrap();
        if changed {
            assert!(frames.is_empty());
        } else {
            let pics = videos(&frames);
            assert_eq!(pics.len(), 2);
            assert_eq!(pics[0].vvc_source.as_ref().unwrap().pes.len(), 2);
            for (i, df) in pics.into_iter().enumerate() {
                assert_eq!(df.dts_ticks_rel, i as u64 * STEP);
                assert!(!df.after_discontinuity);
                check_source(&raw, df, 0);
            }
        }
    }
}

#[test]
fn segment_end_never_spends_the_timestamp_or_sources_of_a_partial_next_aud() {
    let [idr, _] = tid1_prefix_aps_units();
    let bytes = body(&idr);
    for cut in 1..=5 {
        let mut cc = 11;
        let mut raw = [
            start(implicit_pair()),
            pes(PID, &mut cc, Some(BASE), None, &[&bytes[..], EOS].concat()),
            clock_packet(PID, BASE + 1),
        ]
        .concat();
        let timed_seq = (raw.len() / TS_PACKET_LEN) as u64;
        raw.extend(pes(PID, &mut cc, Some(BASE + STEP), None, &bytes[..cut]));
        let split = raw.len();
        raw.extend(pes(PID, &mut cc, None, None, &bytes[cut..]));
        let reference = trace(&raw, 41, Default::default()).unwrap();
        assert_eq!(videos(&reference).len(), 2);
        let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
        let mut frames = vec![];
        demux
            .push_bytes_traced(&raw[..split], collect(&mut frames))
            .unwrap();
        demux.finish_segment_traced(collect(&mut frames)).unwrap();
        assert!(
            demux.pending_vvc_packet_seqs().any(|seq| seq == timed_seq),
            "cut {cut}"
        );
        demux
            .push_bytes_traced(&raw[split..], collect(&mut frames))
            .unwrap();
        demux.finish_eof_traced(collect(&mut frames)).unwrap();
        assert_eq!(frames.len(), reference.len());
        for (df, expected) in frames.iter().zip(&reference) {
            assert_eq!(df.dts_ticks_rel, expected.dts_ticks_rel);
            assert_eq!(df.vvc_source, expected.vvc_source);
            assert_eq!(df.packet_seqs, expected.packet_seqs);
        }
        for df in videos(&frames) {
            check_source(&raw, df, 0);
        }
        assert_eq!(demux.pending_vvc_packet_seqs().next(), None);
    }
}

#[test]
fn a_late_eob_can_complete_an_eos_picture_without_becoming_a_new_au() {
    let [idr, _] = tid1_prefix_aps_units();
    for (prefix, clock) in [
        (tables(), vec![]),
        (start(implicit_pair()), vec![]),
        (start(implicit_pair()), clock_packet(PID, BASE + 1)),
    ] {
        for cut in 0..EOB.len() {
            let mut cc = 3;
            let mut raw = [
                prefix.clone(),
                pes(
                    PID,
                    &mut cc,
                    Some(BASE),
                    None,
                    &[&body(&idr)[..], EOS, &EOB[..cut]].concat(),
                ),
                clock.clone(),
            ]
            .concat();
            let split = raw.len();
            raw.extend(pes(PID, &mut cc, None, None, &EOB[cut..]));
            let reference = trace(&raw, 109, Default::default()).unwrap();
            assert_eq!(videos(&reference).len(), 1);
            let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
            let mut frames = vec![];
            demux
                .push_bytes_traced(&raw[..split], collect(&mut frames))
                .unwrap();
            demux.finish_segment_traced(collect(&mut frames)).unwrap();
            demux
                .push_bytes_traced(&raw[split..], collect(&mut frames))
                .unwrap();
            demux.finish_segment_traced(collect(&mut frames)).unwrap();
            demux.finish_eof_traced(collect(&mut frames)).unwrap();
            assert_eq!(frames.len(), reference.len());
            assert_eq!(frames[1].dts_ticks_rel, 0);
            check_source(&raw, &frames[1], 0);
            if cut > 0 || (clock.is_empty() && prefix != tables()) {
                assert_eq!(frames[1].vvc_source, reference[1].vvc_source);
            }
            assert_eq!(demux.pending_vvc_packet_seqs().next(), None);
        }
    }
}

#[test]
fn consecutive_non_pcr_discontinuity_flags_keep_the_restarted_pes() {
    let [idr, trail] = tid1_prefix_aps_units();
    let bytes = body(&idr);
    let section = PmtSection::new(1, 0, pid(MID), vec![], implicit_pair()).unwrap();
    for repeats in [1, 2] {
        let mut high = 2;
        let mut raw = [
            encode_pat(DEFAULT_PMT_PID, 0),
            wrap_psi_packet(pid(DEFAULT_PMT_PID), 0, &section.encode_to_bytes().unwrap()),
            pes(PID, &mut 0, Some(BASE), None, &bytes),
            pes(HIGH, &mut high, Some(BASE + STEP), None, &body(&trail)),
        ]
        .concat();
        let start = (raw.len() / TS_PACKET_LEN) as u64;
        let header = PesHeader::with_timestamps(
            stream_id::VIDEO_MIN,
            bytes.len(),
            Some(Timestamp33::new_masked(BASE + 2 * STEP)),
            None,
            false,
        )
        .unwrap();
        let data = [&header.encode_to_bytes().unwrap()[..], &bytes].concat();
        let (mut offset, mut n) = (0, 0);
        while offset < data.len() {
            let af = AdaptationField {
                discontinuity_indicator: n < repeats,
                ..Default::default()
            };
            let (packet, used) =
                TsPacket::pack_payload(pid(PID), n == 0, 8 + n, Some(af), &data[offset..]).unwrap();
            raw.extend(packet.encode_to_bytes().unwrap());
            offset += used;
            n += 1;
        }
        assert!(n >= 2);
        raw.extend(pes(
            HIGH,
            &mut high,
            Some(BASE + 3 * STEP),
            None,
            &body(&trail),
        ));
        let mut frames = vec![];
        let mut discontinuities = vec![];
        let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
        demux
            .push_bytes_traced(&raw, |event| match event {
                DemuxTraceEvent::Packet(packet) if packet.discontinuity => {
                    discontinuities.push(packet.packet_seq)
                }
                DemuxTraceEvent::Frame(df) => frames.push(*df),
                _ => (),
            })
            .unwrap();
        demux.finish_eof_traced(collect(&mut frames)).unwrap();
        let pics = videos(&frames);
        assert_eq!(pics.len(), 2, "flags {repeats}, marked {discontinuities:?}");
        assert_eq!(discontinuities, [start]);
        assert_eq!(demux.cc_discontinuities(), 0);
        for (i, df) in pics.iter().enumerate() {
            assert_eq!(df.dts_ticks_rel, (i as u64 + 2) * STEP);
            assert_eq!(df.after_discontinuity, i == 0);
            assert!(df.packet_seqs.iter().all(|&seq| seq >= start));
            check_source(&raw, df, 0);
        }
    }
}

#[test]
fn scrambled_vvc_packet_cannot_bridge_a_partial_picture_after_error() {
    let [idr, trail] = tid1_prefix_aps_units();
    let bytes = body(&idr);
    let (mut root, mut high) = (7, 1);
    let mut raw = [
        start(implicit_pair()),
        pes(PID, &mut root, Some(BASE), None, &bytes[..64]),
    ]
    .concat();
    let mut scrambled = pes(PID, &mut root, Some(BASE + STEP), None, &[1]);
    scrambled[3] |= 0x80;
    raw.extend(&scrambled);
    let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
    let mut frames = vec![];
    assert!(matches!(
        demux.push_bytes_traced(&raw, collect(&mut frames)),
        Err(MpegTsAdapterError::ScrambledStreamUnsupported { pid: PID })
    ));
    assert_eq!(demux.pending_vvc_packet_seqs().next(), None);
    let split = raw.len();
    raw.extend(pes(PID, &mut root, None, None, &bytes[64..]));
    raw.extend(pes(
        HIGH,
        &mut high,
        Some(BASE + 2 * STEP),
        None,
        &body(&trail),
    ));
    let start = (raw.len() / TS_PACKET_LEN) as u64;
    raw.extend(pes(PID, &mut root, Some(BASE + 3 * STEP), None, &bytes));
    raw.extend(pes(
        HIGH,
        &mut high,
        Some(BASE + 4 * STEP),
        None,
        &body(&trail),
    ));
    demux
        .push_bytes_traced(&raw[split..], collect(&mut frames))
        .unwrap();
    demux.finish_eof_traced(collect(&mut frames)).unwrap();
    let pics = videos(&frames);
    assert_eq!(pics.len(), 2);
    assert!(pics[0].after_discontinuity);
    for df in pics {
        assert!(df.packet_seqs.iter().all(|&seq| seq >= start));
        check_source(&raw, df, 0);
    }
}

#[test]
fn muxed_ptl_update_preserves_the_previous_temporal_pictures_and_history() {
    let [idr, trail] = tid1_prefix_aps_units();
    let (first, second) = (body(&idr), body(&trail));
    for change in [false, true] {
        let mut next = first.clone();
        if change {
            let syntax = VvcAnnexB::decode_exact(first.as_slice()).unwrap();
            let sps = syntax
                .units()
                .iter()
                .find(|u| u.nal.header().nal_unit_type == VvcNaluType::SpsNut)
                .unwrap();
            let level = sps.nal_range.start + 5;
            assert_eq!(next[level], 51);
            next[level] = 64;
        }
        let (mut root, mut high) = (1, 4);
        let original = [
            start(implicit_pair()),
            pes(PID, &mut root, Some(BASE), None, &first),
            pes(HIGH, &mut high, Some(BASE + STEP), None, &second),
            pes(PID, &mut root, Some(BASE + 2 * STEP), None, &next),
            pes(HIGH, &mut high, Some(BASE + 3 * STEP), None, &second),
        ]
        .concat();
        let source = trace(&original, 91, Default::default()).unwrap();
        assert_eq!(videos(&source).len(), 4);
        let plan = VvcTemporalPlan::try_new(
            pid(PID),
            [
                (pid(PID), VvcTemporalRange::try_new(0, 0).unwrap()),
                (pid(HIGH), VvcTemporalRange::try_new(1, 1).unwrap()),
            ],
        )
        .unwrap();
        let mut mux = MpegTsMuxer::new_with_vvc_temporal_plan(Default::default(), plan).unwrap();
        let mut raw = BytesMut::new();
        for df in &source {
            mux.push_frame(&df.frame, &mut raw).unwrap();
        }
        let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
        let mut frames = vec![];
        let mut versions = vec![];
        demux
            .push_bytes_traced(&raw, |event| match event {
                DemuxTraceEvent::Frame(df) => frames.push(*df),
                DemuxTraceEvent::Psi(mpegts_adapter::PsiEvent::Pmt { section, .. }) => {
                    versions.push(section.version_number)
                }
                _ => (),
            })
            .unwrap();
        demux.finish_eof_traced(collect(&mut frames)).unwrap();
        assert_eq!(versions, [0, u8::from(change)]);
        let pics = videos(&frames);
        assert_eq!(
            pics.iter().map(|df| df.dts_ticks_rel).collect::<Vec<_>>(),
            [0, STEP, 2 * STEP, 3 * STEP]
        );
        for (i, (df, expected)) in pics.iter().zip(videos(&source)).enumerate() {
            assert_eq!(df.vvc_config_generation, Some(i as u64 + 1));
            assert_eq!(df.physical_pid, expected.physical_pid);
            assert!(!df.after_discontinuity);
            assert_eq!(
                unit_of(&df.frame).config(),
                unit_of(&expected.frame).config()
            );
            check_source(&raw, df, 0);
        }
    }
}

#[test]
fn a_temporarily_absent_subset_cannot_stall_later_pictures_past_their_clock() {
    let [idr, trail] = tid1_prefix_aps_units();
    let (first, second) = (body(&idr), body(&trail));
    for ahead in [false, true] {
        let mut raw = start(declarations(&[(PID, 0, 0), (HIGH, 1, 1)]));
        let (mut root, mut high) = (11, 3);
        for i in 0..12 {
            let ticks = BASE + i * STEP;
            raw.extend(if i == 1 {
                pes(HIGH, &mut high, Some(ticks), None, &second)
            } else {
                pes(PID, &mut root, Some(ticks), None, &first)
            });
            let mut pcr = clock_packet(PID, if ahead { ticks - STEP / 2 } else { ticks + 90 });
            pcr[3] |= root.wrapping_sub(1) & 15;
            raw.extend(pcr);
        }
        let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
            max_pes_packets: 6,
            ..Default::default()
        });
        let mut frames = vec![];
        for chunk in raw.chunks(113) {
            demux
                .push_bytes_traced(chunk, collect(&mut frames))
                .unwrap();
        }
        assert_eq!(videos(&frames).len(), if ahead { 11 } else { 12 });
        assert!(demux.pending_vvc_packet_seqs().count() <= 3);
        demux.finish_eof_traced(collect(&mut frames)).unwrap();
        let pics = videos(&frames);
        assert_eq!(pics.len(), 12);
        for (i, df) in pics.iter().enumerate() {
            assert_eq!(df.dts_ticks_rel, i as u64 * STEP);
            assert_eq!(df.physical_pid, pid(if i == 1 { HIGH } else { PID }));
            check_source(&raw, df, 0);
        }
    }
}

#[test]
fn vvenc_one_base_picture_then_only_subsets_drains_live_across_dts_wrap() {
    let base = (1u64 << 33) - 2 * STEP;
    let (mut low, mut high) = (0, 0);
    let mut raw = start(implicit_pair());
    let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
    let mut frames = vec![];
    for (i, au) in pictures().iter().enumerate() {
        let (p, c) = if i == 0 {
            (PID, &mut low)
        } else {
            (HIGH, &mut high)
        };
        raw.extend(pes(
            p,
            c,
            Some(base + (POC[i] + 8) * STEP),
            Some(base + i as u64 * STEP),
            au,
        ));
        let mut clock = clock_packet(PID, base + i as u64 * STEP - STEP / 2);
        clock[3] |= low.wrapping_sub(1) & 15;
        raw.extend(clock);
    }
    let mut last = clock_packet(PID, base + 12 * STEP);
    last[3] |= low.wrapping_sub(1) & 15;
    raw.extend(last);
    for chunk in raw.chunks(23) {
        demux
            .push_bytes_traced(chunk, collect(&mut frames))
            .unwrap();
    }
    let before = frames.len();
    let pending = demux.pending_vvc_packet_seqs().count();
    assert_eq!(demux.cc_discontinuities(), 0);
    demux.finish_eof_traced(collect(&mut frames)).unwrap();
    assert_eq!(frames.len(), 13);
    for (i, df) in frames[1..].iter().enumerate() {
        assert_eq!(df.dts_ticks_rel, i as u64 * STEP);
        assert_eq!(df.pts_ticks_rel, (POC[i] + 8) * STEP);
        check_source(&raw, df, 0);
        assert!(
            unit_of(&df.frame)
                .config()
                .sequence()
                .timing_hrd
                .as_ref()
                .is_none_or(|hrd| hrd
                    .sublayers
                    .iter()
                    .all(|s| s.low_delay_hrd_flag != Some(true)))
        );
    }
    assert_eq!((before, pending), (13, 0));
}

#[test]
fn sparse_clock_probe_waits_for_complete_input_and_restores_the_original_sources() {
    let bytes = pictures();
    let first = &bytes[0];
    let parsed = VvcAnnexB::decode_exact(first.as_slice()).unwrap();
    let vcl = parsed
        .units()
        .iter()
        .find(|n| n.nal.header().nal_unit_type.is_vcl())
        .unwrap();
    let cut = vcl.nal_range.start + codec_vvc::VvcNaluHeader::LEN;
    let low_delay = timed_vtm_picture(30_000, &[0x80, 0x09, 0xc2]);
    for (head, next, resume) in [
        (&first[..cut], vec![], Some(&first[cut..])),
        (
            &first[..],
            pes(PID, &mut 0, Some(BASE + 3 * STEP), None, &first[..2]),
            Some(&first[2..]),
        ),
        (&low_delay[..], vec![], None),
        (
            &first[..],
            TsPacket::pack_payload(pid(PID), true, 0, None, &[0, 0, 1, stream_id::VIDEO_MIN])
                .unwrap()
                .0
                .encode_to_bytes()
                .unwrap()
                .to_vec(),
            None,
        ),
    ] {
        let (mut root, mut high) = (11, 3);
        let mut raw = [start(implicit_pair()), send(PID, &mut root, BASE, 0, head)].concat();
        if !next.is_empty() {
            let mut next = next;
            next[3] = (next[3] & 0xf0) | root;
            root = (root + 1) & 15;
            raw.extend(next);
        }
        raw.extend(send(HIGH, &mut high, BASE, 1, &bytes[1]));
        raw.extend(send(HIGH, &mut high, BASE, 2, &bytes[2]));
        let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
        let mut frames = vec![];
        demux.push_bytes_traced(&raw, collect(&mut frames)).unwrap();
        let retained = demux.pending_vvc_packet_seqs().collect::<Vec<_>>();
        let total = demux.total_buffered_bytes();
        for ticks in [BASE, BASE + 2 * STEP] {
            let pcr = clock_packet(PID, ticks);
            raw.extend(&pcr);
            demux.push_bytes_traced(&pcr, collect(&mut frames)).unwrap();
            assert!(frames.is_empty());
            assert_eq!(
                demux.pending_vvc_packet_seqs().collect::<Vec<_>>(),
                retained
            );
            assert_eq!(demux.total_buffered_bytes(), total);
        }
        if let Some(rest) = resume {
            let tail = pes(PID, &mut root, None, None, rest);
            raw.extend(&tail);
            demux
                .push_bytes_traced(&tail, collect(&mut frames))
                .unwrap();
            assert!(!frames.is_empty());
            demux.finish_eof_traced(collect(&mut frames)).unwrap();
            assert_eq!(
                videos(&frames).len(),
                if head.len() < first.len() { 3 } else { 4 }
            );
            for df in videos(&frames) {
                check_source(&raw, df, 0);
            }
        } else {
            demux.reset_timeline();
            assert_eq!(demux.pending_vvc_packet_seqs().next(), None);
        }
    }
}

fn with_dci(mut bytes: Vec<u8>, level: u8) -> Vec<u8> {
    let parsed = VvcAnnexB::decode_exact(bytes.as_slice()).unwrap();
    let aud = &parsed.units()[0];
    assert_eq!(aud.nal.header().nal_unit_type, VvcNaluType::AudNut);
    bytes.splice(
        aud.packet.end..aud.packet.end,
        [0, 0, 0, 1, 0, 0x69, 0, 2, level, 0x80, 0, 0x40],
    );
    bytes
}

#[test]
fn dci_constrains_all_temporal_descriptors_and_must_not_change_between_idrs() {
    let pictures = pictures();
    let first = with_dci(pictures[0].clone(), 64);
    for offender in [None, Some(PID), Some(HIGH)] {
        let mut streams = declarations(&[(PID, 0, 2), (HIGH, 3, 5)]);
        if let Some(p) = offender {
            let stream = streams
                .iter_mut()
                .find(|e| e.elementary_pid == pid(p))
                .unwrap();
            for descriptor in &mut stream.descriptors {
                if let TsDescriptor::VvcVideo(video) = descriptor {
                    assert!(video.frame_only_constraint_flag);
                    video.frame_only_constraint_flag = false;
                }
            }
        }
        let mut raw = start(streams);
        raw.extend(send(PID, &mut 5, BASE, 0, &first));
        let mut high = 14;
        for (i, data) in pictures.iter().enumerate().skip(1) {
            raw.extend(send(HIGH, &mut high, BASE, i, data));
        }
        let result = trace(&raw, 79, Default::default());
        if let Some(p) = offender {
            assert!(
                matches!(result, Err(MpegTsAdapterError::UnsupportedVvc { pid, .. }) if pid == p),
                "offender {p}"
            );
        } else {
            let frames = result.unwrap();
            assert_eq!(videos(&frames).len(), 12);
            for df in videos(&frames) {
                check_source(&raw, df, 0);
            }
        }
    }
    for discarded in [false, true] {
        let mut conflict = with_dci(first.clone(), 67);
        if discarded {
            let parsed = VvcAnnexB::decode_exact(conflict.as_slice()).unwrap();
            let header = parsed.units()[1].packet.end - parsed.units()[1].nal.encoded_len();
            conflict[header] |= 0x40; // nuh_reserved_zero_bit
        }
        let raw = [
            start(implicit_pair()),
            pes(PID, &mut 3, Some(BASE), None, &conflict),
        ]
        .concat();
        let result = trace(&raw, 23, Default::default());
        if discarded {
            assert_eq!(videos(&result.unwrap()).len(), 1);
        } else {
            assert!(matches!(
                result,
                Err(MpegTsAdapterError::UnsupportedVvc {
                    pid: PID,
                    reason: "VVC DCI changed within a bitstream"
                })
            ));
        }
    }
    for level in [64, 67] {
        let mut cc = 3;
        let raw = [
            start(implicit_pair()),
            pes(PID, &mut cc, Some(BASE), None, &first),
            pes(
                PID,
                &mut cc,
                Some(BASE + STEP),
                None,
                &with_dci(pictures[0].clone(), level),
            ),
        ]
        .concat();
        let result = trace(&raw, 131, Default::default());
        if level == 64 {
            assert_eq!(videos(&result.unwrap()).len(), 2);
        } else {
            assert!(matches!(
                result,
                Err(MpegTsAdapterError::UnsupportedVvc {
                    pid: PID,
                    reason: "VVC DCI changed within a bitstream"
                })
            ));
        }
    }
}

fn pat_part(tsid: u16, version: u8, section: u8, selected: bool, cc: u8) -> Vec<u8> {
    use mpegts_formats::{PatProgram, PatSection};
    let mut pat = PatSection::new(
        tsid,
        version,
        vec![PatProgram {
            program_number: if selected { 1 } else { 2 + u16::from(section) },
            pid: pid(if selected {
                DEFAULT_PMT_PID
            } else {
                DEFAULT_PMT_PID + 1 + u16::from(section)
            }),
        }],
    )
    .unwrap();
    pat.section_number = section;
    pat.last_section_number = 1;
    wrap_psi_packet(Pid::PAT, cc, &pat.encode_to_bytes().unwrap())
}

#[test]
fn an_absent_program_in_one_pat_section_is_not_a_removal_from_the_table() {
    let [idr, trail] = tid1_prefix_aps_units();
    for program_number in [None, Some(1)] {
        let mut raw = [
            pat_part(1, 0, 0, true, 0),
            pat_part(1, 0, 1, false, 1),
            update(implicit_pair(), 0, 0),
            pes(PID, &mut 6, Some(BASE), None, &body(&idr)),
            // New current version in reverse arrival order, including a
            // repeated section. Do not infer removal on the first section.
            pat_part(1, 1, 1, false, 2),
            pat_part(1, 1, 1, false, 3),
            pat_part(1, 1, 0, true, 4),
            pes(HIGH, &mut 1, Some(BASE + STEP), None, &body(&trail)),
        ]
        .concat();
        let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
            program_number,
            ..Default::default()
        });
        let mut frames = vec![];
        demux.push_bytes_traced(&raw, collect(&mut frames)).unwrap();
        assert_eq!(demux.stream_info().unwrap().video_pid, Some(pid(PID)));
        demux.finish_eof_traced(collect(&mut frames)).unwrap();
        assert_eq!(videos(&frames).len(), 2);
        for df in videos(&frames) {
            check_source(&raw, df, 0);
        }
        // Do not combine different transport stream IDs or versions.
        for (cc, part) in [
            pat_part(1, 2, 0, false, 5),
            pat_part(2, 2, 1, false, 6),
            pat_part(2, 3, 0, false, 7),
            pat_part(2, 3, 1, false, 8),
        ]
        .into_iter()
        .enumerate()
        {
            raw.extend(&part);
            demux
                .push_bytes_traced(&part, collect(&mut frames))
                .unwrap();
            assert_eq!(demux.stream_info().is_none(), cc == 3);
        }
    }
}

#[test]
fn duplicate_payload_may_advance_the_selected_pcr_across_wrap_without_new_sources() {
    let base = (1u64 << 33) - 1;
    let mut cc = 9;
    let mut raw = [
        start(implicit_pair()),
        pes(PID, &mut cc, Some(base), None, &VTM[..SECOND]),
    ]
    .concat();
    let source_seq = (raw.len() / TS_PACKET_LEN) as u64;
    let second = &VTM[SECOND..THIRD];
    let header = PesHeader::with_timestamps(
        stream_id::VIDEO_MIN,
        second.len(),
        Some(Timestamp33::new_masked(base + STEP)),
        None,
        false,
    )
    .unwrap()
    .encode_to_bytes()
    .unwrap();
    let data = [&header[..], second].concat();
    let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
    let mut frames = vec![];
    let mut offset = 0;
    for (i, ticks) in [base - 1, base + 1].into_iter().enumerate() {
        let af = AdaptationField {
            pcr: Some(Pcr::new(Timestamp33::new_masked(ticks).get(), 0).unwrap()),
            ..Default::default()
        };
        let (pkt, used) = TsPacket::pack_payload(pid(PID), true, cc, Some(af), &data).unwrap();
        assert_eq!(used, data.len());
        if i == 1 {
            // The same CC and payload cannot authorize a clock change if
            // another header bit changed as well (§2.4.3.3).
            let mut altered = pkt.clone();
            altered.transport_priority = !altered.transport_priority;
            let mut invalid = MpegTsStreamDemuxEngine::new(Default::default());
            let mut out = Vec::new();
            invalid.push_bytes(&raw, &mut out).unwrap();
            invalid
                .push_bytes(&altered.encode_to_bytes().unwrap(), &mut out)
                .unwrap();
            assert_eq!(invalid.latest_pcr().unwrap().base, base - 1);
            assert!(out.is_empty());
        }
        raw.extend(pkt.encode_to_bytes().unwrap());
        demux
            .push_bytes_traced(&raw[offset..], collect(&mut frames))
            .unwrap();
        offset = raw.len();
        assert_eq!(frames.len(), 2 * i);
    }
    assert_eq!(
        demux.pending_vvc_packet_seqs().collect::<Vec<_>>(),
        [source_seq]
    );
    demux.finish_eof_traced(collect(&mut frames)).unwrap();
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[2].packet_seqs.as_slice(), [source_seq]);
    assert_eq!(frames[2].dts_ticks_rel, STEP);
    assert_eq!(demux.cc_discontinuities(), 0);
    for df in videos(&frames) {
        check_source(&raw, df, 0);
    }
}

#[test]
fn a_ptl_update_never_relabels_the_dci_of_an_earlier_pes() {
    let bytes = pictures();
    let first = with_dci(bytes[0].clone(), 64);
    let good = declarations(&[(PID, 0, 2), (HIGH, 3, 5)]);
    let mut bad = good.clone();
    for descriptor in &mut bad[1].descriptors {
        if let TsDescriptor::VvcVideo(video) = descriptor {
            video.frame_only_constraint_flag = false;
        }
    }
    for bad_first in [true, false] {
        let (old, new) = if bad_first {
            (&bad, &good)
        } else {
            (&good, &bad)
        };
        let first_pes = send(PID, &mut 6, BASE, 0, &first);
        for split in [TS_PACKET_LEN, first_pes.len()] {
            let raw = [
                start(old.clone()),
                first_pes[..split].to_vec(),
                update(new.clone(), 1, 1),
                first_pes[split..].to_vec(),
                send(HIGH, &mut 5, BASE, 1, &bytes[1]),
            ]
            .concat();
            let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
            let mut frames = vec![];
            demux.push_bytes_traced(&raw, collect(&mut frames)).unwrap();
            assert!(matches!(
                demux.finish_eof_traced(collect(&mut frames)),
                Err(MpegTsAdapterError::UnsupportedVvc { pid: HIGH, .. })
            ));
            assert_eq!(frames.len(), if bad_first { 0 } else { 2 });
            if !bad_first {
                check_source(&raw, &frames[1], 0);
            }
        }
    }

    // With a committed DCI a contradictory update can be rejected at
    // the PMT itself, before changing clocks, packet queues or bindings.
    let mut high = 3;
    let mut raw = [
        start(good.clone()),
        send(PID, &mut 6, BASE, 0, &first),
        send(HIGH, &mut high, BASE, 1, &bytes[1]),
        send(HIGH, &mut high, BASE, 2, &bytes[2]),
        clock_packet(PID, BASE),
    ]
    .concat();
    let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
    let mut frames = vec![];
    demux.push_bytes_traced(&raw, collect(&mut frames)).unwrap();
    assert_eq!(frames.len(), 2);
    let before = demux.pending_vvc_packet_seqs().collect::<Vec<_>>();
    assert!(!before.is_empty());
    let invalid = update(bad, 1, 1);
    raw.extend(&invalid);
    assert!(matches!(
        demux.push_bytes_traced(&invalid, collect(&mut frames)),
        Err(MpegTsAdapterError::UnsupportedVvc { pid: HIGH, .. })
    ));
    assert_eq!(demux.pending_vvc_packet_seqs().collect::<Vec<_>>(), before);
    let offset = raw.len();
    raw.extend(update(good, 1, 2));
    raw.extend(send(HIGH, &mut high, BASE, 3, &bytes[3]));
    demux
        .push_bytes_traced(&raw[offset..], collect(&mut frames))
        .unwrap();
    demux.finish_eof_traced(collect(&mut frames)).unwrap();
    assert_eq!(videos(&frames).len(), 4);
    for df in videos(&frames) {
        assert!(!df.after_discontinuity);
        check_source(&raw, df, 0);
    }
}
