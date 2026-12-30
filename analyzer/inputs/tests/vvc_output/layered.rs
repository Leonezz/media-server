//! VTM 24 output picture lists, with one physical first-VCL record per PU.
use super::*;
use analyzer_inputs::ingest::elementary::{FrameAssembly, VvcProjection, VvcRestartParameter};

#[path = "../../../../codec/vvc/tests/support/layered_suffix.rs"]
mod suffix;

const GROUPED: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-grouped.vvc");
const ILRP: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-ilrp.vvc");
const CHAIN: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain.vvc");
const CHAIN_MULTI: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain-multi.vvc");
const MULTI_SBCOL: &[u8] =
    include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain-multi-sbcol.vvc");
const CHAIN_COL: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain-col.vvc");
const CHAIN_SBCOL: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain-sbcol.vvc");
const CHAIN_AFFINE: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain-affine.vvc");
const AFFINE_SHIFT: &[u8] =
    include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain-affine-shift.vvc");
const AFFINE_LATER: &[u8] =
    include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain-affine-later.vvc");
const AFFINE_PAIRS: &[u8] =
    include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain-affine-pairs.vvc");
const AFFINE_INHERITED: &[u8] =
    include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain-affine-inherited.vvc");
const AFFINE_ABOVE: &[u8] =
    include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain-affine-above.vvc");
const AFFINE_PROJECTED: &[u8] =
    include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain-affine-projected.vvc");
const CHAIN_TMVP: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain-tmvp.vvc");
const CHAIN_LISTS: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-ilrp-chain-lists.vvc");
const SCALED_ILRP: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-scaled-ilrp.vvc");
const MIXED_ILRP: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-mixed-ilrp.vvc");
const SPATIAL: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-spatial.vvc");
const INDEPENDENT: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-ols.vvc");

fn delayed_independent() -> Vec<u8> {
    let mut data = INDEPENDENT.to_vec();
    // Both SPSs signal a DPB capacity of three with one reorder slot.
    for i in [48, 407] {
        assert_eq!(data[i], 0x5f);
        data[i] = 0xd7;
    }
    data
}

fn spatial_first_au() -> Vec<u8> {
    // The same OLS, with OPI Htid reduced from 4 to 0.
    let mut first = SPATIAL[..782].to_vec();
    assert_eq!(first[13], 0xd5);
    first[13] = 0xd1;
    first
}

fn targets(s: &AnalysisSession) -> Vec<u32> {
    s.presentation()
        .displays()
        .iter()
        .map(|d| d.target.unwrap().0)
        .collect()
}

#[test]
fn a_layered_restart_requires_its_vps_operating_point_and_original_layer_survey() {
    use codec_vvc::access::{VvcLayerSurvey, VvcOlsPlan, VvcOperatingPoint};

    let s = raw(GROUPED.to_vec());
    let index = assemblies(&s).unwrap();
    let first = &index.frames()[0];
    let (source, survey) = index.vvc_layered_restart(first.record).unwrap();
    assert_eq!(source, SubUnitId(2));
    assert!(
        index
            .vvc_layered_restart(index.frames()[1].record)
            .is_none()
    );
    let stream = VvcAnnexB::decode_exact(Bytes::from_static(GROUPED)).unwrap();
    let vps = &stream.units()[source.0 as usize].nal;
    let sps = &stream.units()[3].nal;
    let target = VvcOperatingPoint::try_new(1, 0).unwrap();
    let restored = VvcOlsPlan::restore(vps, target, survey).unwrap();
    assert_eq!(restored.operating_point(), target);
    assert!(VvcOlsPlan::restore(sps, target, survey).is_err());
    assert!(VvcOlsPlan::restore(vps, target, VvcLayerSurvey::default()).is_err());
    for (ols, htid) in [(0, 0), (2, 0), (1, 1)] {
        let invalid = VvcOperatingPoint::try_new(ols, htid).unwrap();
        assert!(VvcOlsPlan::restore(vps, invalid, survey).is_err());
    }
}

#[test]
fn a_hidden_suffix_anchors_both_pus_at_the_first_actual_use() {
    // Even with truncated CABAC the NAL/PH parse retains its exact origins.
    // Pixel replay is responsible for reporting the damaged enhancement PU.
    for (data, delayed) in [
        (suffix::from_hidden(false), false),
        (suffix::from_hidden(true), true),
        (suffix::damaged_producer(), false),
    ] {
        let s = raw(data);
        let index = assemblies(&s).unwrap();
        let frames = index.frames();
        assert_eq!(frames.len(), 12, "{:?}", s.diagnostics);
        assert_eq!(s.presentation().pictures()[4].output, PictureOutput::Hidden);
        let source = SubUnitId(21);
        assert!(frames[4].group.contains(&(source.0 as usize)));
        assert!(source.0 < frames[5].coded.start as u32);
        assert!(
            index
                .vvc_restart_parameters(&frames[6])
                .any(|set| matches!(set, VvcRestartParameter::Unit(id) if id == source))
        );
        let consumer = if delayed { 9 } else { 7 };
        assert!(
            index
                .vvc_active_parameters(&frames[consumer])
                .any(|set| matches!(set, VvcRestartParameter::Unit(id) if id == source))
        );
        assert_eq!(
            index.vvc_layered_restart(frames[6].record).unwrap().0,
            SubUnitId(26)
        );
        assert_eq!(
            s.presentation().restart(frames[6].record) == Restart::Candidate,
            delayed
        );
        for (i, f) in frames.iter().enumerate() {
            let anchor = if delayed && matches!(i, 6 | 7) { 6 } else { 0 };
            assert_eq!(
                s.reference_lists(f.record)
                    .unwrap()
                    .replay_start(&s, f.record),
                Some(frames[anchor].record)
            );
            assert_eq!(f.reconstruction_supported, i % 2 == 1);
        }
    }
}

#[test]
fn a_switch_requires_the_exact_delivered_suffix_even_when_the_nal_is_identical() {
    for tid in [0, 2] {
        // The T4 → T0 → T4 sequence has identical suffixes at 13 and
        // 27. Both variants pass all 14 DPHs in VTM with a fixed T4.
        let [middle, next] = suffix::temporal_switch(tid);
        let mut first = middle.clone();
        first[13] = 0xd5;
        let s = raw([first, middle, next].concat());
        let index = assemblies(&s).unwrap();
        let frames = index.frames();
        assert_eq!(frames.len(), 11, "{:?}", s.diagnostics);
        assert_eq!(index.vvc_projection(SubUnitId(13)), VvcProjection::Original);
        assert_eq!(
            index.vvc_projection(SubUnitId(27)),
            if tid == 0 {
                VvcProjection::Original
            } else {
                VvcProjection::Excluded
            }
        );
        assert!(
            index
                .vvc_active_parameters(&frames[7])
                .any(|set| matches!(set, VvcRestartParameter::Unit(SubUnitId(27))))
        );
        assert_eq!(
            s.presentation().restart(frames[4].record),
            Restart::Candidate
        );
        for (i, f) in frames.iter().enumerate().skip(6) {
            let refs = s.picture_references(f.record).unwrap();
            let PictureDetails::ReferenceSet { decode_start, .. } = refs.details else {
                panic!()
            };
            assert_eq!(decode_start, (tid == 0).then_some(frames[2].record));
            assert_eq!(
                record_preview_compatible(&s, s.frame(f.record).unwrap()),
                tid == 0 && i != 6
            );
        }
    }
}

#[test]
fn a_suffix_cannot_flow_down_a_layer_or_across_a_gap() {
    // The AUD closes the last valid group before the forbidden_zero_bit.
    let gap = [0, 0, 0, 1, 0x80, 0x61, 0x6a];
    let higher = suffix::lmcs(&ILRP[221..239], 1, 0, 0);
    let same = suffix::lmcs(&ILRP[430..448], 1, 1, 0);
    for (bytes, failed) in [
        (
            [ILRP, &higher, &ILRP[..221], &ILRP[239..562], ILRP].concat(),
            29,
        ),
        (
            [
                ILRP,
                &same,
                &ILRP[..7],
                &gap,
                &ILRP[..430],
                &ILRP[448..562],
                ILRP,
            ]
            .concat(),
            36,
        ),
    ] {
        let s = raw(bytes);
        let frames = assemblies(&s).unwrap().frames();
        assert_eq!(frames.len(), 12, "{:?}", s.diagnostics);
        assert_eq!(frames[5].record, s.frames[21].id);
        assert!(
            s.diagnostics
                .iter()
                .any(|d| d.frame_id == Some(s.frames[failed].id)
                    && d.code == "VVC_ASSEMBLY_UNRESOLVED"
                    && d.detail.contains("vvc.missing_parameter_set"))
        );
        assert_eq!(
            s.presentation().restart(frames[6].record),
            Restart::Candidate
        );
        assert_eq!(
            s.nearest_restart_before(frames[11].record),
            Some(frames[6].record)
        );
    }
}

#[test]
fn htid_switch_releases_prior_outputs_before_the_new_cvss() {
    let first = spatial_first_au();
    let bytes = [SPATIAL, &first].concat();
    for eob in [false, true] {
        let s = raw(if eob { with_eob(&bytes) } else { bytes.clone() });
        let g = s.presentation();
        assert_eq!(g.pictures().len(), 9);
        let expected = [1, 5, 4, 6, 3, 8];
        assert_eq!(targets(&s), expected[..5 + usize::from(eob)]);
        let frames = assemblies(&s).unwrap().frames();
        for event in g.displays().iter().take(5) {
            assert_eq!(event.trigger, g.pictures()[7].producer);
            let frame = &frames[event.target.unwrap().0 as usize];
            assert_eq!(s.display_clock_record(event.id), Some(frame.record));
            assert!(s.display_time(event.id).is_none());
        }
        let base = s.picture_references(frames[7].record).unwrap();
        assert!(base.dpb.before.is_empty());
        assert!(base.dpb.marking.is_random_access_reset());
    }
}

// Htid 0 is declared by a late OPI at a CRA. The next IDR inherits that
// restriction but uses the original decoding target (§§7.4.3.2 and 8.1.1).
const LOW: &[u8] = &[0, 0, 0, 1, 0, 0x61, 0x4a];
const HIGH: &[u8] = &[0, 0, 0, 1, 0, 0x61, 0x6a];

fn inherited_stream(end: usize) -> Vec<u8> {
    let d = refresh::VVENC;
    [&d[..480], LOW, &d[refresh::CRA_START..3083], &d[..end]].concat()
}

fn at_tid(bytes: Vec<u8>, tid: u8) -> AnalysisSession {
    use analyzer_inputs::{ByteSource, InputOptions, VvcOperatingPoint, formats};
    InputOptions::default()
        .with_vvc_operating_point(VvcOperatingPoint::try_new(0, tid).unwrap())
        .open_source(
            ByteSource::from_bytes("selected.vvc", bytes.into()),
            formats::VVC_ANNEX_B,
        )
        .unwrap()
}

fn sole_assembly_error(s: &AnalysisSession, record: usize, range: &str) {
    assert_eq!(s.diagnostics.len(), 1, "{:?}", s.diagnostics);
    let issue = &s.diagnostics[0];
    assert_eq!(issue.code, "VVC_ASSEMBLY_INVALID");
    assert_eq!(issue.frame_id, Some(s.frames[record].id));
    assert_eq!(issue.packet_id, Some(s.packets[record].id));
    assert!(issue.detail.contains(range), "{}", issue.detail);
    assert!(s.sub_units[record].label.contains(" (assembly:"));
}

const LOW_DELAY: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-hrd-low-delay.vvc");

#[test]
fn unusable_bp_keeps_the_picture_and_reports_its_original_payload() {
    let mut bytes = LOW_DELAY.to_vec();
    // Set the initial CPB removal delay to zero, escaping the new zero run.
    bytes.splice(161..163, [0, 0, 3]);
    let s = raw(bytes);
    assert_eq!(s.presentation().displays().len(), 7);
    assert_eq!(s.diagnostics.len(), 1, "{:?}", s.diagnostics);
    let issue = &s.diagnostics[0];
    assert_eq!(issue.code, "VVC_BUFFERING_PERIOD_INVALID");
    assert_eq!(issue.severity, analyzer_inputs::DiagnosticSeverity::Warning);
    assert_eq!(issue.frame_id, Some(s.frames[2].id));
    assert_eq!(issue.packet_id, Some(s.packets[2].id));
    assert!(
        issue.detail.contains("153..167, RBSP byte 2"),
        "{}",
        issue.detail
    );
    assert!(
        issue.detail.contains("initial CPB removal delay"),
        "{}",
        issue.detail
    );
    assert!(!s.sub_units[2].label.contains("(assembly:"));
}

#[test]
fn missing_picture_timing_in_a_valid_period_points_at_the_first_slice() {
    let mut bytes = LOW_DELAY.to_vec();
    bytes.drain(693..704);
    let s = raw(bytes);
    sole_assembly_error(&s, 15, "696..721");
    let frames = assemblies(&s).unwrap().frames();
    assert_eq!(frames.len(), 7);
    let error = s.reference_error(frames[3].record).unwrap();
    assert!(matches!(
        yams_diagnostics::find_source::<VvcCodecError>(error),
        Some(VvcCodecError::InvalidPicture {
            reason: "missing PT in an active buffering period"
        })
    ));
}

#[test]
fn one_late_vcl_byte_changes_the_following_removal_and_output_constraints() {
    assert_eq!(raw(LOW_DELAY.to_vec()).presentation().displays().len(), 7);
    for (byte, mask, reason) in [
        (604, 4, "VVC removal interval violates FrVal"),
        (394, 0x20, "VVC output interval violates FrVal"),
    ] {
        let mut bytes = LOW_DELAY.to_vec();
        bytes[byte] ^= mask;
        let s = raw(bytes.clone());
        sole_assembly_error(&s, 12, "600..608");
        let frames = assemblies(&s).unwrap().frames();
        let error = s.reference_error(frames[2].record).unwrap();
        assert!(matches!(
            yams_diagnostics::find_source::<VvcCodecError>(error),
            Some(VvcCodecError::InvalidPicture { reason: r }) if *r == reason
        ));
        let report = yams_diagnostics::DiagnosticReport::capture(error).to_string();
        assert!(report.contains("references.vvc_picture_timing"), "{report}");

        // One fewer FD byte keeps AU 1 on its nominal removal tick.
        assert_eq!(bytes.remove(442), 0xff);
        let exact = raw(bytes);
        assert!(exact.diagnostics.is_empty(), "{:?}", exact.diagnostics);
        assert_eq!(exact.presentation().displays().len(), 7);
    }
}

#[test]
fn earlier_cbr_backlog_is_proven_by_the_last_filler_nal() {
    let mut bytes = LOW_DELAY.to_vec();
    // Clear the AU 2 output delay, move a shorter FD to AU 6 and
    // signal a 256-byte CBR buffer with the corresponding initial pair.
    bytes[605] = 0;
    let mut filler: Vec<_> = bytes[437..538].to_vec();
    filler.drain(5..11);
    bytes.splice(1068..1068, filler);
    bytes.drain(437..538);
    bytes[161..163].copy_from_slice(&[0x16, 0x80]);
    bytes.splice(128..131, [0x04, 0x88]);
    let s = raw(bytes.clone());
    sole_assembly_error(&s, 25, "969..1061");
    let frames = assemblies(&s).unwrap().frames();
    let error = s.reference_error(frames[6].record).unwrap();
    assert!(matches!(
        yams_diagnostics::find_source::<VvcCodecError>(error),
        Some(VvcCodecError::InvalidPicture {
            reason: "VVC coded picture buffer overflow"
        })
    ));
    let report = yams_diagnostics::DiagnosticReport::capture(error).to_string();
    assert!(report.contains("references.vvc_hrd_bytes"), "{report}");
    // The VBR schedule has a real idle interval and fits the same CPB.
    bytes[129] &= !0x80;
    let vbr = raw(bytes);
    assert!(vbr.diagnostics.is_empty(), "{:?}", vbr.diagnostics);
    assert_eq!(vbr.presentation().displays().len(), 7);
}

#[test]
fn reordered_output_interval_points_to_the_original_pt_even_at_a_later_eob() {
    const B: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-pt-spacing-b.vvc");
    // Each edit delays one output. The violation belongs to the subsequent
    // PT in presentation order, even if that picture was decoded earlier.
    for (byte, nal, range) in [(928, 11, "784..793"), (609, 20, "1145..1153")] {
        let mut bytes = B.to_vec();
        bytes[byte] ^= 0x10;
        let excerpt = raw(bytes[..bytes.len() - 5].to_vec());
        assert!(
            excerpt
                .diagnostics
                .iter()
                .all(|d| d.code != "VVC_ASSEMBLY_INVALID")
        );
        let lower = at_tid(bytes.clone(), 3);
        assert!(lower.diagnostics.is_empty(), "{:?}", lower.diagnostics);
        assert_eq!(lower.presentation().displays().len(), 3);
        for s in [raw(bytes.clone()), at_tid(bytes, 4)] {
            sole_assembly_error(&s, nal, range);
            let frames = assemblies(&s).unwrap().frames();
            assert_eq!(frames.len(), 6);
            let error = s.reference_error(frames[5].record).unwrap();
            assert!(matches!(
                yams_diagnostics::find_source::<VvcCodecError>(error),
                Some(VvcCodecError::InvalidPicture {
                    reason: "VVC output interval violates FrVal"
                })
            ));
            let report = yams_diagnostics::DiagnosticReport::capture(error).to_string();
            // Skip payloadType and payloadSize in the unescaped SEI.
            assert!(
                report.contains("references.vvc_picture_timing") && report.contains("rbsp_byte=2"),
                "{report}"
            );
        }
    }
}

#[test]
fn deferred_sps_conflict_keeps_its_physical_source_and_the_next_group() {
    // The first SPS packet is 117 bytes. POC 0 ends at 1830. Both VTM
    // pictures still use SPS 0. Insert unreferenced SPS 1 before the PPS,
    // then repeat or redefine it between the P picture's AUD and PH.
    let left = include_bytes!("../../../../codec/vvc/tests/vtm-subpic-half-left.vvc");
    let right = include_bytes!("../../../../codec/vvc/tests/vtm-subpic-half-right.vvc");
    let spare = |data: &[u8]| {
        let mut sps = data[..117].to_vec();
        sps[6] |= 0x10;
        sps
    };
    let first = [&left[..117], &spare(left), &left[117..1830]].concat();
    let aud = &[0, 0, 0, 1, 0, 0xa1, 0x18][..];
    let idr = [&[0, 0, 0, 1, 0, 0xa1, 0x88][..], &left[..1830]].concat();
    for conflict in [false, true] {
        let sps = spare(if conflict { right } else { left });
        for tail in [&[][..], &idr] {
            let bytes = [first.as_slice(), aud, &sps, &left[1830..], tail].concat();
            for s in [raw(bytes.clone()), at_tid(bytes, 0)] {
                let frames = assemblies(&s).unwrap().frames();
                assert_eq!(frames[0].group, 0..7);
                assert_eq!(s.packets[8].byte_range, 1954..2071);
                assert_eq!(s.sub_units[8].byte_range, 1958..2071);
                if conflict {
                    sole_assembly_error(&s, 8, "bytes 1958..2071");
                    assert!(!s.sub_units[12].label.contains(" (assembly:"));
                } else {
                    assert!(s.diagnostics.is_empty(), "{:?}", s.diagnostics);
                    assert_eq!(frames[1].group, 7..13);
                }
                assert_eq!(
                    frames.len(),
                    1 + usize::from(!conflict) + usize::from(!tail.is_empty())
                );
                if !tail.is_empty() {
                    let last = frames.last().unwrap();
                    assert_eq!(last.group, 13..20);
                    assert_eq!(s.presentation().restart(last.record), Restart::Candidate);
                }
            }
        }
    }

    // The RADL after a second IDR leaves a provisional inherited Htid
    // conflict. That earlier source must not absorb the next CRA's SPS error.
    let d = refresh::VVENC;
    let bytes = [
        inherited_stream(0).as_slice(),
        &spare(left),
        &d[..761],
        &spare(right),
        &d[refresh::CRA_START..3083],
    ]
    .concat();
    for s in [raw(bytes.clone()), at_tid(bytes, 1)] {
        sole_assembly_error(&s, 13, "bytes 1912..2025");
    }
}

#[test]
fn only_a_late_opi_in_the_same_cvs_can_resolve_an_inherited_conflict() {
    let d = refresh::VVENC;
    let idr = &d[..480];
    let cra = &d[refresh::CRA_START..3083];
    let prior = inherited_stream(refresh::CRA_START);
    for (opi, next, last) in [(HIGH, idr, 29), (&[][..], idr, 28), (HIGH, cra, 30)] {
        let stream = [prior.as_slice(), opi, next].concat();
        for bytes in [with_eob(&stream), stream] {
            for s in [raw(bytes.clone()), at_tid(bytes, 4)] {
                let frames = assemblies(&s).unwrap().frames();
                assert_eq!(frames.len(), 19, "{:?}", s.diagnostics);
                assert_eq!(frames[17].record, s.frames[25].id);
                let current = frames[18].record;
                assert_eq!(current, s.frames[last].id);
                if next == cra {
                    assert!(s.diagnostics.is_empty(), "{:?}", s.diagnostics);
                } else {
                    // No pending output, replay state or references from
                    // the broken CVS can be inherited by this new IDR.
                    sole_assembly_error(&s, 11, "bytes 1514..1791");
                    let graph = s.presentation();
                    assert_eq!(graph.restart(current), Restart::Candidate);
                    assert!(s.picture_references(current).unwrap().dpb.before.is_empty());
                    assert!(
                        graph
                            .displays()
                            .iter()
                            .all(|e| e.trigger != graph.pictures()[18].producer
                                || e.target == Ok(PictureId(18)))
                    );
                }
            }
        }
    }
}

#[test]
fn an_opi_error_preserves_validated_slots_but_a_damaged_nal_does_not() {
    let prior = inherited_stream(refresh::CRA_START);
    let slice = &refresh::VVENC[148..480]; // IDR without its own SPS or PPS.
    let damaged = &[0, 0, 0, 1, 0x80, 0x61, 0x6a][..]; // forbidden_zero_bit
    for gap in [&[][..], damaged] {
        let bytes = with_eob(&[prior.as_slice(), gap, HIGH, slice].concat());
        for s in [raw(bytes.clone()), at_tid(bytes, 4)] {
            let frames = assemblies(&s).unwrap().frames();
            let idr = s.frames[s.frames.len() - 2].id;
            if gap.is_empty() {
                sole_assembly_error(&s, 11, "bytes 1514..1791");
                let last = frames.last().unwrap();
                assert_eq!(last.record, idr);
                assert_eq!(s.presentation().restart(idr), Restart::Candidate);
                let FrameSyntax::Vvc {
                    parameters: Some(ref sets),
                    ..
                } = last.syntax
                else {
                    panic!()
                };
                assert_eq!(&**sets, &[SubUnitId(8), SubUnitId(9), SubUnitId(6)]);
            } else {
                assert!(s.frames[26].is_corrupted);
                assert!(frames.iter().all(|f| f.record < idr));
                assert_ne!(s.presentation().restart(idr), Restart::Candidate);
                assert!(
                    s.diagnostics
                        .iter()
                        .any(|i| i.frame_id == Some(idr) && i.code == "VVC_ASSEMBLY_UNRESOLVED"),
                    "{:?}",
                    s.diagnostics
                );
                assert!(!s.sub_units[11].label.contains(" (assembly:"));
            }
        }
    }
}

#[test]
fn terminal_conflicts_refer_to_the_first_radl_even_when_the_last_au_is_buffered() {
    for (end, tid, committed) in [(761, 1, 3), (refresh::CRA_START, 4, 17)] {
        for delimiter in [None, Some(VvcNaluType::EosNut), Some(VvcNaluType::EobNut)] {
            let mut bytes = inherited_stream(end);
            if let Some(kind) = delimiter {
                append(
                    &mut bytes,
                    &VvcNalUnit::try_new(VvcNaluHeader::new(kind), Bytes::new()).unwrap(),
                );
            }
            for s in [raw(bytes.clone()), at_tid(bytes, tid)] {
                sole_assembly_error(&s, 11, "bytes 1514..1791");
                assert_eq!(assemblies(&s).unwrap().frames().len(), committed);
            }
        }
    }
}

#[test]
fn inherited_ols_failure_names_the_excluded_layer_vcl() {
    let mut first = INDEPENDENT[..389].to_vec();
    first[13] = 0xe5; // OLS 0 includes only layer zero.
    let bytes = [first.as_slice(), &INDEPENDENT[..7], &INDEPENDENT[14..748]].concat();
    for bytes in [with_eob(&bytes), bytes] {
        let s = raw(bytes);
        assert_eq!(s.presentation().pictures().len(), 1);
        sole_assembly_error(&s, 21, "bytes 955..1071");
    }
}

#[test]
fn independent_ols_switch_preserves_pending_output() {
    // The new CVS selects layer 3 with the earlier parameter sets.
    let b = delayed_independent();
    let bytes = [
        b.as_slice(),
        &b[..13],
        &[0xd1, 0x40],
        &b[569..755],
        &b[848..948],
        &b[1036..],
    ]
    .concat();
    let s = raw(with_eob(&bytes));
    let g = s.presentation();
    assert_eq!(g.pictures().len(), 6);
    assert_eq!(targets(&s), [0, 1, 2, 3, 4, 5]);
    assert_eq!(g.displays()[2].trigger, g.pictures()[3].producer);
}

#[test]
fn an_eob_is_final_even_if_the_next_opi_changes() {
    let tail = spatial_first_au();
    let s = raw([with_eob(SPATIAL), with_eob(&tail)].concat());
    assert_eq!(s.presentation().pictures().len(), 7);
    assert_eq!(targets(&s), [1, 5, 4, 6, 3]);
    let issue = s
        .diagnostics
        .iter()
        .find(|i| i.code == "VVC_ASSEMBLY_INVALID")
        .unwrap();
    assert_eq!(issue.frame_id, Some(s.frames[35].id));
    assert!(s.sub_units[35].label.contains(" (assembly:"));
    assert!(!s.sub_units[34].label.contains(" (assembly:"));
}

#[test]
fn invalid_ols_is_attributed_to_the_original_opi_at_the_next_aud_or_eof() {
    for end in [748, INDEPENDENT.len()] {
        let mut bytes = INDEPENDENT[..end].to_vec();
        bytes[13] = 0xe5; // OLS zero excludes the coded layer 3
        let s = raw(bytes);
        let issue = s
            .diagnostics
            .iter()
            .find(|i| i.code == "VVC_ASSEMBLY_INVALID")
            .unwrap();
        assert_eq!(issue.frame_id, Some(s.frames[1].id));
        assert_eq!(issue.packet_id, Some(s.packets[1].id));
        assert!(issue.detail.contains("bytes 11..14"));
        assert!(s.sub_units[1].label.contains(" (assembly:"));
        assert!(!s.sub_units[14].label.contains(" (assembly:"));
        if end > 748 {
            assert!(!s.sub_units[15].label.contains(" (assembly:"));
        }
    }
}

#[test]
fn a_rejected_physical_au_does_not_consume_the_next_cvss_delimiter() {
    let mut broken = INDEPENDENT[..748].to_vec();
    broken[13] = 0xe5;
    let s = raw(with_eob(&[broken.as_slice(), ILRP].concat()));
    assert_eq!(s.presentation().pictures().len(), 6, "{:?}", s.diagnostics);
    assert_eq!(targets(&s), [1, 3, 5]);
    assert_eq!(s.diagnostics.len(), 1);
    assert_eq!(s.diagnostics[0].frame_id, Some(s.frames[1].id));
    assert_eq!(assemblies(&s).unwrap().frames()[0].group.start, 15);
}

#[test]
fn invalid_upper_layer_does_not_release_prior_output_or_link_it_to_a_later_restart() {
    let b = delayed_independent();
    let mut broken = ILRP[..562].to_vec();
    broken[457] = 0x53; // L0 ilrp_idx = 1, with only direct layer 0 available.
    let bytes = [b.as_slice(), &broken, ILRP].concat();
    let s = raw(with_eob(&bytes));
    let g = s.presentation();
    assert_eq!(g.pictures().len(), 9, "{:?}", s.diagnostics);
    assert_eq!(targets(&s), [0, 1, 4, 6, 8]);
    let issue = s
        .diagnostics
        .iter()
        .find(|i| i.code == "VVC_ASSEMBLY_INVALID")
        .unwrap();
    assert_eq!(issue.frame_id, Some(s.frames[25 + 11].id));
}

#[test]
fn independent_and_layered_readers_exchange_only_output_obligations() {
    let b = delayed_independent();
    let independent = [&b[..13], &[0xe5], &b[14..389], &b[748..848], &b[941..1036]].concat();
    let forward = [b.as_slice(), ILRP].concat();
    let reverse = [GROUPED, &independent].concat();
    for (input, first, expected) in [
        (forward, 3, &[0, 1, 2, 4, 6, 8][..]),
        (reverse, 6, &[0, 1, 2, 3, 4, 5, 6, 7, 8][..]),
    ] {
        let s = raw(with_eob(&input));
        let g = s.presentation();
        assert_eq!(g.pictures().len(), 9, "{:?}", s.diagnostics);
        assert_eq!(targets(&s), expected);
        assert_eq!(
            g.displays()[first - 1].trigger,
            g.pictures()[first].producer
        );
        let frames = assemblies(&s).unwrap().frames();
        let refs = s.picture_references(frames[first].record).unwrap();
        assert!(refs.dpb.before.is_empty());
        assert!(refs.dpb.marking.is_random_access_reset());
    }
}

fn key(frame: &FrameAssembly) -> (u8, i32) {
    let FrameSyntax::Vvc { layer, poc, .. } = frame.syntax else {
        panic!("expected VVC");
    };
    (layer.spatial, poc.unwrap())
}

#[test]
fn layered_outputs_have_distinct_records_no_synthetic_clock_and_one_verified_anchor() {
    for (data, count, expected) in [
        (
            GROUPED,
            6,
            &[(0, 0), (1, 0), (0, 1), (1, 1), (0, 2), (1, 2)][..],
        ),
        (ILRP, 6, &[(1, 0), (1, 1), (1, 2)]),
        (SCALED_ILRP, 6, &[(1, 0), (1, 1), (1, 2)]),
        (MIXED_ILRP, 7, &[(1, 0), (1, 1), (1, 2), (1, 3), (1, 4)]),
        (SPATIAL, 7, &[(1, 0), (1, 1), (1, 2), (1, 3), (1, 4)]),
    ] {
        for eob in [false, true] {
            let session = raw(if eob { with_eob(data) } else { data.to_vec() });
            let graph = session.presentation();
            let frames = assemblies(&session).unwrap().frames();
            assert_eq!(frames.len(), count);
            assert_eq!(graph.pictures().len(), count);
            assert!(
                session
                    .analysis_views(session.tracks[0].id)
                    .iter()
                    .any(|view| view.kind == ViewKind::References)
            );
            for (i, frame) in frames.iter().enumerate() {
                let (layer, poc) = key(frame);
                let picture = &graph.pictures()[i];
                let action = graph.action(picture.producer).unwrap();
                assert_eq!(action.record, frame.record);
                assert_eq!(picture.layer.unwrap().spatial, layer);
                assert_eq!(picture.layer.unwrap().extended, None);
                let refs = session.picture_references(frame.record).unwrap();
                assert_eq!(refs.poc, i64::from(poc));
                assert_eq!(
                    refs.slices[0].sub_unit_id,
                    SubUnitId(frame.coded.start as u32)
                );
                assert_eq!(refs.dpb.marking.is_random_access_reset(), i == 0);
                if i != 0 {
                    let previous = &frames[i - 1];
                    assert!(previous.record < frame.record);
                    assert_eq!(
                        refs.dpb.before,
                        session
                            .picture_references(previous.record)
                            .unwrap()
                            .dpb
                            .after
                    );
                }
                let start = (data != SPATIAL).then_some(frames[0].record);
                let PictureDetails::ReferenceSet { decode_start, .. } = refs.details else {
                    panic!()
                };
                assert_eq!(decode_start, start);
                assert_eq!(session.nearest_restart_before(frame.record), start);
                let visible = start.is_some() && expected.contains(&(layer, poc));
                assert_eq!(frame.reconstruction_supported, visible);
                assert_eq!(
                    record_preview_compatible(&session, session.frame(frame.record).unwrap()),
                    visible
                );
                assert_eq!(
                    graph.restart(frame.record) == Restart::Candidate,
                    start == Some(frame.record)
                );
                let restart = assemblies(&session)
                    .unwrap()
                    .vvc_layered_restart(frame.record);
                assert_eq!(
                    restart.map(|(id, _)| id),
                    (start == Some(frame.record)).then_some(SubUnitId(2))
                );
                if !expected.contains(&(layer, poc)) {
                    assert_eq!(picture.output, PictureOutput::Hidden);
                    assert!(graph.first_display_for_picture(picture.id).is_none());
                } else if !eob {
                    assert_eq!(picture.output, PictureOutput::Implicit);
                }
            }
            let actual = graph
                .displays()
                .iter()
                .map(|event| {
                    let target = graph.picture(event.target.unwrap()).unwrap();
                    let frame = &frames[target.id.0 as usize];
                    assert_eq!(event.trigger, graph.pictures().last().unwrap().producer);
                    assert_eq!(session.display_clock_record(event.id), Some(frame.record));
                    assert!(session.display_time(event.id).is_none());
                    key(frame)
                })
                .collect::<Vec<_>>();
            assert_eq!(actual, if eob { expected } else { &[] });
        }
    }
}

#[test]
fn both_lists_resolve_to_the_exact_earlier_pu_without_duplicate_dependents() {
    for (data, layers) in [
        (ILRP, &[0, 1][..]),
        (CHAIN, &[0, 2, 3][..]),
        (AFFINE_PROJECTED, &[0, 2, 3][..]),
    ] {
        let session = raw(data.to_vec());
        let frames = assemblies(&session).unwrap().frames();
        assert_eq!(frames.len(), layers.len() * 3);
        for i in 0..3 {
            let first = i * layers.len();
            for j in 1..layers.len() {
                let lower = &frames[first + j - 1];
                let upper = &frames[first + j];
                assert_eq!(key(lower), (layers[j - 1], i as i32));
                assert_eq!(key(upper), (layers[j], i as i32));
                assert_ilrp(&session, lower, upper);
            }
            if layers.len() == 3 {
                assert!(
                    session
                        .reference_dependents(frames[first].record)
                        .iter()
                        .all(|&id| id != frames[first + 2].record)
                );
            }
        }
    }
}

fn assert_ilrp(session: &AnalysisSession, base: &FrameAssembly, upper: &FrameAssembly) {
    let (layer_id, poc) = key(base);
    assert_eq!(base.group, upper.group);
    assert!(base.coded.end <= upper.coded.start);
    let refs = session.picture_references(upper.record).unwrap();
    assert_eq!(
        refs.slices[0].sub_unit_id,
        SubUnitId(upper.coded.start as u32)
    );
    assert_eq!(refs.slices[0].slice_type, SliceKind::B);
    assert_eq!(
        refs.slices[0].lists,
        [vec![Some(base.record)], vec![Some(base.record)]]
    );
    assert!(refs.dpb.before.iter().any(|e| e.frame == base.record));
    assert_eq!(
        session
            .reference_dependents(base.record)
            .iter()
            .filter(|&&id| id == upper.record)
            .count(),
        1
    );
    let PictureDetails::ReferenceSet { rps, .. } = &refs.details else {
        panic!()
    };
    assert_eq!(rps.len(), 1);
    assert_eq!(
        rps[0].target,
        ReferenceTarget::InterLayer {
            layer_id,
            poc: i64::from(poc)
        }
    );
    assert!(rps[0].used);
    assert_eq!(rps[0].source.frame_id(), Some(base.record));
    let summary = refs.rps_summary().unwrap();
    assert!(summary.contains(&format!(
        "ILRP layer {layer_id} POC {poc} → #{}",
        base.record.0
    )));
}

#[test]
fn a_chained_ols_keeps_the_three_layers_and_two_output_obligations_distinct() {
    assert_eq!(targets(&raw(CHAIN.to_vec())), [1, 2]);
    let session = raw(with_eob(CHAIN));
    let frames = assemblies(&session).unwrap().frames();
    assert_eq!(targets(&session), [1, 2, 4, 5, 7, 8]);
    for (i, frame) in frames.iter().enumerate() {
        assert_eq!(frame.reconstruction_supported, i % 3 != 0);
        assert_eq!(
            session.nearest_restart_before(frame.record),
            Some(frames[0].record)
        );
    }
    for event in session.presentation().displays().iter() {
        let frame = &frames[event.target.unwrap().0 as usize];
        assert_eq!(session.display_clock_record(event.id), Some(frame.record));
        assert!(session.display_time(event.id).is_none());
    }

    // Omit the middle PU (VCL and DPH) at POC 1. The base at that POC
    // is present, but is not a direct reference of the top layer.
    let gap = [&CHAIN[..783], &CHAIN[875..]].concat();
    let broken = raw(with_eob(&gap));
    assert_layer_failure(
        &broken,
        3,
        "missing direct reference layer in this AU",
        Some(0),
    );
}

#[test]
fn dependent_layers_keep_the_real_list_order_and_a_candidate_until_cu_decode() {
    for data in [
        CHAIN_MULTI,
        CHAIN_COL,
        CHAIN_SBCOL,
        CHAIN_AFFINE,
        AFFINE_SHIFT,
        AFFINE_LATER,
        AFFINE_PAIRS,
        AFFINE_INHERITED,
        AFFINE_ABOVE,
        AFFINE_PROJECTED,
        CHAIN_TMVP,
        CHAIN_LISTS,
    ] {
        let session = raw(with_eob(data));
        let caps = session.track_capabilities(session.tracks[0].id).unwrap();
        // The selected RPL names both lower layers in CHAIN_MULTI.
        // Affine candidate availability still needs the CU walk.
        assert!(caps.indexed && caps.syntax_inspectable && caps.preview_compatible);
        let frames = assemblies(&session).unwrap().frames();
        assert_eq!(targets(&session), [1, 2, 4, 5, 7, 8]);
        for (i, frame) in frames.iter().enumerate() {
            assert_eq!(frame.reconstruction_supported, i % 3 != 0);
            assert_eq!(
                session.nearest_restart_before(frame.record),
                Some(frames[0].record)
            );
            let refs = session.picture_references(frame.record).unwrap();
            if i % 3 == 0 {
                continue;
            }
            let mut l0 = vec![Some(frames[i - 1].record)];
            if data == CHAIN_MULTI && i % 3 == 2 {
                l0.insert(0, Some(frames[i - 2].record));
            } else if i >= 3 && (data == CHAIN_TMVP || data == CHAIN_LISTS) {
                l0.insert(0, Some(frames[i - 3].record));
            }
            let mut l1 = l0.clone();
            if data == CHAIN_LISTS && i % 3 == 2 {
                l1.reverse();
            }
            assert_eq!(refs.slices[0].lists, [l0, l1]);
            if data != CHAIN_MULTI && i % 3 == 2 {
                for list in &refs.slices[0].lists {
                    assert!(!list.contains(&Some(frames[i - 2].record)));
                }
            }
        }
    }
}

#[test]
fn a_hidden_long_term_reference_does_not_replace_either_direct_layer() {
    let s = raw(with_eob(MULTI_SBCOL));
    let frames = assemblies(&s).unwrap().frames();
    assert_eq!(targets(&s), [1, 2, 4, 5]);
    let base = s.picture_references(frames[3].record).unwrap();
    let PictureDetails::ReferenceSet { rps, .. } = &base.details else {
        panic!()
    };
    assert!(rps.iter().any(|r| r.used
        && r.target == ReferenceTarget::LongTermLsb(0)
        && r.source.frame_id() == Some(frames[0].record)));
    for start in [0, 3] {
        let [base, middle, top] = std::array::from_fn(|i| &frames[start + i]);
        assert_ilrp(&s, base, middle);
        assert!(middle.reconstruction_supported && top.reconstruction_supported);
        let direct = vec![Some(base.record), Some(middle.record)];
        let refs = s.picture_references(top.record).unwrap();
        assert_eq!(refs.slices[0].lists, [direct.clone(), direct]);
    }
}

#[test]
fn spatial_rpr_retains_list_slot_and_the_physical_layer_zero_record() {
    for (data, expected) in [
        (SPATIAL, &[(0, 0, 0), (0, 1, 0), (4, 0, 1), (4, 1, 0)][..]),
        (MIXED_ILRP, &[(0, 0, 0), (0, 1, 0), (4, 0, 1), (4, 1, 0)]),
        (
            SCALED_ILRP,
            &[
                (0, 0, 0),
                (0, 1, 0),
                (1, 0, 0),
                (1, 1, 0),
                (2, 0, 0),
                (2, 1, 0),
            ],
        ),
    ] {
        let session = raw(data.to_vec());
        let index = assemblies(&session).unwrap();
        let frames = index.frames();
        let mut seen = Vec::new();
        for (i, frame) in frames.iter().enumerate() {
            let refs = session.picture_references(frame.record).unwrap();
            let (layer, poc) = key(frame);
            for slice in &refs.slices {
                for scale in index.vvc_resampled_references(slice.sub_unit_id) {
                    assert_eq!(layer, 1);
                    let lower = &frames[i - 1];
                    assert_eq!(key(lower), (0, poc));
                    assert_eq!(lower.group, frame.group);
                    assert!(lower.coded.end <= frame.coded.start);
                    assert!(scale.active && scale.scale.constraints_active);
                    assert_eq!((scale.scale.x, scale.scale.y), (10_923, 10_923));
                    assert_eq!(scale.poc, poc);
                    assert_eq!(scale.frame, Some(lower.record));
                    assert_eq!(slice.lists[scale.list][scale.index], scale.frame);
                    seen.push((poc, scale.list, scale.index));
                }
            }
        }
        assert_eq!(seen, expected);
    }
}

#[test]
fn mixed_lists_keep_layer_identity_when_a_local_picture_reuses_the_base_poc() {
    let s = raw(with_eob(MIXED_ILRP));
    let frames = assemblies(&s).unwrap().frames();
    assert_eq!(
        frames.iter().map(key).collect::<Vec<_>>(),
        [(0, 0), (1, 0), (0, 4), (1, 4), (1, 2), (1, 1), (1, 3)]
    );
    assert_eq!(targets(&s), [1, 5, 4, 6, 3]);
    // VTM -p 1 -t 4. The enhancement at POC 4 uses POC 0 of layer 1
    // and POC 4 of layer 0 in opposite list order. POC 2 must instead
    // select layer 1 at both POCs.
    for (i, lists) in [
        (3, [[1, 2], [2, 1]]),
        (4, [[1, 3], [3, 1]]),
        (5, [[1, 4], [4, 3]]),
        (6, [[4, 1], [3, 4]]),
    ] {
        let refs = s.picture_references(frames[i].record).unwrap();
        assert_eq!(
            refs.slices[0].lists,
            lists.map(|ids| ids.map(|j| Some(frames[j].record)).to_vec())
        );
    }
}

#[test]
fn failure_in_one_layer_never_publishes_partial_references_or_pending_output() {
    // Omit layer 1 of the second AU. The third AU first resolves both
    // layer-0 predecessors, then fails to find layer 1 at POC 1.
    let original = raw(GROUPED.to_vec());
    let group = assemblies(&original).unwrap().frames()[2].group.clone();
    let stream = VvcAnnexB::decode_exact(Bytes::from_static(GROUPED)).unwrap();
    let mut damaged = Vec::new();
    for (i, unit) in stream.units().iter().enumerate() {
        if group.contains(&i) && unit.nal.header().nuh_layer_id.get() == 1 {
            continue;
        }
        append(&mut damaged, &unit.nal);
    }
    let session = raw(with_eob(&damaged));
    assert_eq!(assemblies(&session).unwrap().frames().len(), 5);
    assert_layer_failure(&session, 3, "missing active reference picture", None);

    // The enhancement at POC 4 still has the local reference, but the
    // actual layer-0 PU of that AU (VCL and DPH) is missing.
    let missing = [&MIXED_ILRP[..760], &MIXED_ILRP[893..]].concat();
    let session = raw(with_eob(&missing));
    assert_eq!(assemblies(&session).unwrap().frames().len(), 6);
    assert_layer_failure(
        &session,
        2,
        "missing direct reference layer in this AU",
        None,
    );
}

fn assert_layer_failure(
    session: &AnalysisSession,
    failure: usize,
    reason: &str,
    hidden_layer: Option<u8>,
) {
    let index = assemblies(session).unwrap();
    let frames = index.frames();
    assert!(session.presentation().displays().is_empty());
    for frame in frames.range(..failure) {
        assert!(session.picture_references(frame.record).is_some());
        assert!(
            session
                .reference_dependents(frame.record)
                .iter()
                .all(|&id| id < frames[failure].record)
        );
    }
    for frame in frames.range(failure..) {
        let FrameSyntax::Vvc {
            layer, poc, output, ..
        } = frame.syntax
        else {
            panic!()
        };
        assert_eq!(poc, None);
        assert_eq!(
            output,
            if Some(layer.spatial) == hidden_layer {
                PictureOutput::Hidden
            } else {
                PictureOutput::Unknown
            }
        );
        let error = session.reference_error(frame.record).unwrap();
        let expected = if frame.group == frames[failure].group {
            reason
        } else {
            "missing initial CVSS AU"
        };
        assert!(matches!(
            yams_diagnostics::find_source::<VvcCodecError>(error),
            Some(VvcCodecError::InvalidPicture { reason: actual }) if *actual == expected
        ));
        assert!(session.picture_references(frame.record).is_none());
        assert!(
            index
                .vvc_resampled_references(SubUnitId(frame.coded.start as u32))
                .is_empty()
        );
    }
}
