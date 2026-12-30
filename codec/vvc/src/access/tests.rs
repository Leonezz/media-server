use super::*;
use crate::{
    VvcAnnexB, VvcAudPicType, VvcLayerId, VvcNalUnit, VvcNaluHeader, VvcNaluType, VvcSyntax,
    VvcTemporalIdPlus1, tests::assert_coverage,
};
use bytes::Bytes;
use wire_codec::{
    BitHit, BitPos, ByteReader, NodeStatus, SyntaxValue, ValueDomain, WireDecode, WireInspect,
    WireInspectWith,
};

const VTM: &[u8] = include_bytes!("../../../../analyzer/inputs/tests/vtm.vvc");

mod constraints;
mod extraction;
mod headers;
mod inspection;
mod layered;
mod sei_declarations;
mod sei_timing;
mod sequence;
mod video;

fn prefix(layer: u8, mut body: Vec<u8>) -> VvcNalUnit {
    body.push(0x80);
    let mut header = VvcNaluHeader::new(VvcNaluType::PrefixSeiNut);
    header.nuh_layer_id = VvcLayerId::try_from(layer).unwrap();
    VvcNalUnit::try_new(header, wire_codec::ebsp::rbsp_vec_to_ebsp_bytes(body)).unwrap()
}

fn physical(units: Vec<VvcNalUnit>) -> Result<VvcPhysicalAccessUnit<usize>, usize> {
    let mut reader = VvcAccessUnitSplitter::default();
    let mut at = None;
    for (i, nal) in units.into_iter().enumerate() {
        let seen = reader.push_tracked(nal, i, |&id| at = Some(id), Err, |_| {});
        assert!(seen.map_err(|_| at.unwrap_or(i))?.is_none());
    }
    let result = reader.finish_tracked(|&id| at = Some(id), Err, |_| {});
    Ok(result.map_err(|_| at.unwrap())?.unwrap())
}

fn vtm() -> Vec<VvcNalUnit> {
    VvcAnnexB::decode_exact(Bytes::from_static(VTM))
        .unwrap()
        .units()
        .iter()
        .map(|n| n.nal.clone())
        .collect()
}

fn edited(n: &VvcNalUnit, f: impl FnOnce(&mut [u8])) -> VvcNalUnit {
    let mut bytes = n.payload().to_vec();
    f(&mut bytes);
    VvcNalUnit::try_new(n.header(), bytes.into()).unwrap()
}

fn nal(kind: VvcNaluType, payload: &'static [u8]) -> VvcNalUnit {
    VvcNalUnit::try_new(VvcNaluHeader::new(kind), Bytes::from_static(payload)).unwrap()
}

#[test]
fn parameter_snapshot_defers_activation_and_keeps_real_aud_at_the_start() {
    let nals = vtm();
    let mut reader = VvcAccessUnitAssembler::try_with_parameter_sets(&nals[1..5]).unwrap();
    assert!(reader.finish().unwrap().is_none());
    for i in [0, 5, 6] {
        assert!(reader.push(nals[i].clone(), i).unwrap().is_none());
    }
    let idr = reader.finish().unwrap().unwrap();
    assert!(idr.is_random_access());
    assert_eq!(
        idr.units().iter().map(|(_, i)| *i).collect::<Vec<_>>(),
        [0, 5, 6]
    );
    assert_eq!(idr.config().pps(), &nals[2]);
    assert_eq!(idr.units()[0].0.header().nal_unit_type, VvcNaluType::AudNut);
    assert!(VvcAccessUnitAssembler::<()>::try_with_parameter_sets(&nals[..5]).is_err());
    assert!(VvcAccessUnitAssembler::<()>::try_with_parameter_sets(&nals[1..6]).is_err());
    let prior = edited(&nals[2], |payload| payload[5] ^= 0x08);
    assert!(VvcAccessUnitAssembler::<()>::try_with_parameter_sets([&prior, &nals[2]]).is_err());
    // An incomplete old snapshot can be superseded before activation.
    let mut reader = VvcAccessUnitAssembler::try_with_parameter_sets([&prior]).unwrap();
    for n in &nals[..7] {
        reader.push(n.clone(), ()).unwrap();
    }
    assert_eq!(reader.finish().unwrap().unwrap().config(), idr.config());
}

#[test]
fn parameter_history_follows_only_the_committed_assembler_branch() {
    let nals = vtm();
    let read = |assembler: &mut VvcAccessUnitAssembler<usize>, range: std::ops::Range<usize>| {
        for i in range {
            assert!(assembler.push(nals[i].clone(), i).unwrap().is_none());
        }
        assembler.finish().unwrap().unwrap()
    };
    let mut assembler = VvcAccessUnitAssembler::default();
    let first = read(&mut assembler, 0..7);
    let fork = read(&mut assembler.clone(), 7..10);
    let second = read(&mut assembler, 7..10);
    let third = read(&mut assembler, 10..13).without_sources();
    assert_eq!(second, fork);
    assert!(fork.follows(&first.position()));
    assert!(second.follows(&first.position()));
    assert!(third.follows(&second.position()));
    assert!(!third.follows(&fork.position()));
    assert!(!third.follows(&first.position()));
    let mut fresh = VvcAccessUnitAssembler::with_config(first.config().clone());
    let independent = read(&mut fresh, 7..10);
    assert_eq!(independent, second);
    assert!(!independent.follows(&first.position()));
    assembler.reset();
    assert!(!read(&mut assembler, 0..7).follows(&third.position()));
}

#[test]
fn vtm_access_units_keep_original_nal_ranges_and_commit_only_complete_pictures() {
    let stream = VvcAnnexB::decode_exact(Bytes::from_static(VTM)).unwrap();
    let mut assembler = VvcAccessUnitAssembler::default();
    let mut pictures = Vec::new();
    for n in stream.units() {
        if let Some(au) = assembler.push(n.nal.clone(), n.nal_range.clone()).unwrap() {
            pictures.push(au);
        }
    }
    pictures.extend(assembler.finish().unwrap());
    assert!(assembler.finish().unwrap().is_none());
    assert_eq!(pictures.len(), 3);
    assert_eq!(
        pictures.iter().map(|p| p.units().len()).collect::<Vec<_>>(),
        [7, 3, 3]
    );
    assert_eq!(
        pictures
            .iter()
            .map(|p| p.picture_header().ph_pic_order_cnt_lsb)
            .collect::<Vec<_>>(),
        [0, 1, 2]
    );
    assert_eq!(
        pictures
            .iter()
            .map(VvcAccessUnit::is_random_access)
            .collect::<Vec<_>>(),
        [true, false, false]
    );
    let config = pictures[0].config();
    assert_eq!((config.width(), config.height()), (128, 96));
    assert!(config.vps().is_none());
    assert_eq!(config.aps().len(), 2);
    assert!(pictures.iter().all(|au| au.config() == config));
    assert!(config.retained_heap_bytes() > config.sps().encoded_len() + config.pps().encoded_len());
    assert!(pictures[0].retained_heap_bytes() > config.retained_heap_bytes() + VTM.len());
    assert_eq!(pictures[0].slices()[0].sh_alf_aps_id_luma, [7]);
    assert_eq!(pictures[0].picture_header().ph_lmcs_aps_id, Some(0));
    assert_eq!(pictures[0].slices()[0].controls.sh_qp_delta, Some(-6));
    assert_eq!(pictures[1].slices()[0].controls.lists[0].rpl_idx, Some(8));
    assert_eq!(pictures[2].slices()[0].controls.lists[0].rpl_idx, Some(9));
    assert_eq!(
        pictures[2].slices()[0].controls.sh_collocated_ref_idx,
        Some(0)
    );
    for (i, au) in pictures.iter().enumerate() {
        assert_eq!(au.layer_id(), VvcLayerId::BASE);
        assert_eq!(au.temporal_id(), 0);
        assert_eq!(&au.make_aud().unwrap(), &au.units()[0].0);
        assert_eq!(
            au.slices()[0].slice_type(),
            if i == 0 {
                VvcSliceType::I
            } else {
                VvcSliceType::P
            }
        );
        for (n, range) in au.units() {
            assert_eq!(VvcNalUnit::decode_exact(&VTM[range.clone()]).unwrap(), *n);
            if n.header().nal_unit_type.is_vcl() {
                let ctx = VvcSliceContext {
                    config: au.config(),
                    picture_header: None,
                    kind: n.header().nal_unit_type,
                    temporal_id: au.temporal_id(),
                };
                let slice = VvcSliceHeader::inspect_bytes_with(n.payload().clone(), ctx);
                assert_eq!(slice.parsed.unwrap(), au.slices()[0]);
                assert_coverage(&slice.tree, n.payload().len());
                let code = slice.tree.find_by_path("ebsp.rbsp.sh_slice_type");
                if i == 0 {
                    assert!(code.is_none()); // I is inferred for the initial IDR.
                } else {
                    let code = code.unwrap();
                    assert_eq!(code.desc.key, "codec-vvc/slice_layer_rbsp@1.sh_slice_type");
                    assert_eq!(code.value, SyntaxValue::UInt(1));
                    assert_eq!(code.value_info().unwrap().label, "P");
                }
            }
        }
    }
    let all: Vec<_> = pictures
        .into_iter()
        .flat_map(|p| p.without_sources().into_nals())
        .collect();
    assert_eq!(all, vtm());
}

#[test]
fn contextual_inspection_has_the_same_values_and_physical_spans_as_production() {
    let nals = vtm();
    let au = VvcAccessUnit::try_new(None, nals[..7].to_vec()).unwrap();
    let cfg = au.config();
    let sps = VvcSequenceHeader::inspect_bytes(cfg.sps().payload().clone());
    assert_eq!(sps.parsed.as_ref().unwrap(), cfg.sequence());
    assert_coverage(&sps.tree, cfg.sps().payload().len());
    assert_eq!(
        cfg.sequence()
            .ref_pic_lists
            .iter()
            .map(Vec::len)
            .collect::<Vec<_>>(),
        [25, 25]
    );
    let pps = VvcPictureParameters::inspect_bytes_with(cfg.pps().payload().clone(), cfg.sequence());
    assert_eq!(pps.parsed.as_ref().unwrap(), cfg.picture());
    assert_coverage(&pps.tree, cfg.pps().payload().len());
    for n in cfg.aps() {
        let a = VvcAdaptationParameters::inspect_bytes(n.payload().clone());
        let production =
            VvcAdaptationParameters::decode_wire(&mut ByteReader::from_bytes(n.payload().clone()))
                .unwrap();
        assert_eq!(a.parsed.unwrap(), production);
        assert_coverage(&a.tree, n.payload().len());
    }
    let ctx = VvcSliceContext {
        config: cfg,
        kind: VvcNaluType::IdrNLp,
        temporal_id: 0,
        picture_header: None,
    };
    let payload = nals[5].payload().clone();
    let sh = VvcSliceHeader::inspect_bytes_with(payload.clone(), ctx);
    assert_eq!(sh.parsed.unwrap(), au.slices()[0]);
    assert_coverage(&sh.tree, payload.len());
    // Independent FFmpeg trace_headers coordinates include the 16-bit NAL header.
    for (path, bit, len) in [
        ("ebsp.rbsp.picture_header_rbsp.ph_pic_order_cnt_lsb", 22, 8),
        ("ebsp.rbsp.alf_luma[0].sh_alf_aps_id_luma", 41, 3),
    ] {
        let node = sh.tree.find_by_path(path).unwrap();
        assert_eq!(node.span.start.to_wire_bits(), bit - 16);
        assert_eq!(node.span.end.to_wire_bits(), bit - 16 + len);
        assert_eq!(sh.tree.node_at_bit(node.span.start), BitHit::Node(node.id));
    }
    for len in 0..8 {
        let bytes = payload.slice(..len);
        let mut plain = ByteReader::from_bytes(bytes.clone());
        let ordinary = VvcSliceHeader::decode_wire_with(&mut plain, ctx).unwrap_err();
        let (report, rest) = VvcSliceHeader::inspect_prefix_with(bytes, ctx);
        assert_eq!(ordinary.to_string(), report.parsed.unwrap_err().to_string());
        assert_eq!(plain.remaining(), rest.len());
        assert!(!report.tree.diagnostics.is_empty());
    }
}

#[test]
fn alf_clip_indices_resolve_to_bit_depth_relative_thresholds_for_both_planes() {
    // One luma and one chroma filter with zero coefficients. The two-bit
    // clipping indices begin at bit 27 and bit 59, respectively.
    let bytes = Bytes::from_static(&[0x01, 0xe7, 0xff, 0xe3, 0x63, 0x63, 0x7f, 0xfc, 0x8c, 0x80]);
    let report = VvcAdaptationParameters::inspect_bytes(bytes.clone());
    let aps =
        VvcAdaptationParameters::decode_wire(&mut ByteReader::from_bytes(bytes.clone())).unwrap();
    assert_eq!(report.parsed.unwrap(), aps);
    assert_coverage(&report.tree, bytes.len());
    let VvcApsData::Alf(alf) = aps.data else {
        panic!()
    };
    assert_eq!(alf.alf_luma_clip_idx[..4], [0, 1, 2, 3]);
    assert_eq!(alf.alf_chroma_clip_idx[..4], [3, 2, 1, 0]);
    for (code, label) in [
        "2^BitDepth",
        "2^(BitDepth - 3)",
        "2^(BitDepth - 5)",
        "2^(BitDepth - 7)",
    ]
    .into_iter()
    .enumerate()
    {
        let chroma = 3 - code;
        for (path, bit) in [
            (
                format!("luma_clips[0].clip[{code}].alf_luma_clip_idx"),
                27 + code * 2,
            ),
            (
                format!("chroma_filter[0].clip[{chroma}].alf_chroma_clip_idx"),
                59 + chroma * 2,
            ),
        ] {
            let node = report.tree.find_by_path(&path).unwrap();
            assert_eq!(node.span.start.to_wire_bits(), bit as u64);
            assert_eq!(node.value, SyntaxValue::UInt(code as u64));
            assert_eq!(node.value_info().unwrap().label, label);
        }
    }
}

#[test]
fn vtm_missing_dependencies_are_typed_and_a_bare_idr_never_establishes_random_access() {
    let nals = vtm();
    for (remove, expected, expected_id) in [
        (1, "SPS", 0),
        (2, "PPS", 0),
        (3, "LMCS APS", 0),
        (4, "ALF APS", 7),
    ] {
        let mut incomplete = nals[..7].to_vec();
        incomplete.remove(remove);
        assert!(matches!(VvcAccessUnit::try_new(None, incomplete),
            Err(VvcCodecError::MissingParameterSet { kind, id }) if kind == expected && id == expected_id));
    }
    assert!(matches!(
        VvcAccessUnit::try_new(None, vec![nals[5].clone()]),
        Err(VvcCodecError::MissingParameterSet { kind: "PPS", id: 0 })
    ));
    assert!(VvcAccessUnit::try_new(None, Vec::new()).is_err());
    assert!(VvcAccessUnit::try_new(None, nals.clone()).is_err());
    assert!(VvcAccessUnit::try_new(None, nals[..5].to_vec()).is_err());
    let shortened = VvcNalUnit::try_new(nals[5].header(), nals[5].payload().slice(..7)).unwrap();
    let mut units = nals[..5].to_vec();
    units.push(shortened);
    assert!(VvcAccessUnit::try_new(None, units).is_err());
}

#[test]
fn bounded_flush_preserves_parameters_but_an_error_or_loss_clears_them() {
    let nals = vtm();
    let first = VvcAccessUnit::try_new(None, nals[..7].to_vec()).unwrap();
    let mut assembler = VvcAccessUnitAssembler::with_config(first.config().clone());
    for n in &nals[7..10] {
        assert!(assembler.push(n.clone(), ()).unwrap().is_none());
    }
    let middle = assembler.finish().unwrap().unwrap();
    assert_eq!(middle.config(), first.config());
    assert_eq!(middle.picture_header().ph_pic_order_cnt_lsb, 1);
    let repeat = VvcAccessUnit::try_new(Some(first.config().clone()), nals[10..].to_vec()).unwrap();
    assert_eq!(repeat.picture_header().ph_pic_order_cnt_lsb, 2);
    assert_eq!(repeat.random_access(), VvcRandomAccess::None);
    assert!(assembler.push(nals[6].clone(), ()).is_err());
    assert!(matches!(
        assembler.push(nals[8].clone(), ()),
        Err(VvcCodecError::MissingParameterSet { .. })
    ));
    for n in &nals[..7] {
        assembler.push(n.clone(), ()).unwrap();
    }
    assembler.reset();
    assert!(assembler.finish().unwrap().is_none());
    assert!(matches!(
        assembler.push(nals[8].clone(), ()),
        Err(VvcCodecError::MissingParameterSet { .. })
    ));
}

#[test]
fn access_unit_limits_bound_both_pending_nal_count_and_encoded_bytes() {
    use crate::annexb::MAX_ANNEX_B_UNITS;
    use wire_codec::WireCodecError;

    let units = vtm();
    let mut assembler = VvcAccessUnitAssembler::default();
    for _ in 0..MAX_ANNEX_B_UNITS {
        assert!(assembler.push(units[2].clone(), ()).unwrap().is_none());
    }
    assert!(matches!(
        assembler.push(units[2].clone(), ()),
        Err(VvcCodecError::Wire(WireCodecError::LengthOverflow {
            max: MAX_ANNEX_B_UNITS,
            ..
        }))
    ));
    assert!(assembler.finish().unwrap().is_none());
    // Clones share the filler buffer, but the encoded byte budget must
    // charge every occurrence in the pending picture.
    for unit in &units[..7] {
        assembler.push(unit.clone(), ()).unwrap();
    }
    let mut payload = vec![0xff; 64 * 1024];
    payload.push(0x80);
    let filler =
        VvcNalUnit::try_new(VvcNaluHeader::new(VvcNaluType::FdNut), payload.into()).unwrap();
    for _ in 0..1023 {
        assembler.push(filler.clone(), ()).unwrap();
    }
    assert!(matches!(
        assembler.push(filler, ()),
        Err(VvcCodecError::Wire(WireCodecError::LengthOverflow { max, .. }))
            if max == 64 * 1024 * 1024
    ));
    assert!(assembler.finish().unwrap().is_none());
    assert!(matches!(
        assembler.push(units[5].clone(), ()),
        Err(VvcCodecError::MissingParameterSet { .. })
    ));
}

#[test]
fn a_broken_next_picture_cannot_erase_an_already_delimited_prefix() {
    let units = vtm();
    let mut assembler = VvcAccessUnitAssembler::default();
    for (source, nal) in units[..7].iter().enumerate() {
        assert!(assembler.finish_before(nal).unwrap().is_none());
        assert!(assembler.push(nal.clone(), source).unwrap().is_none());
    }
    // Embedded PH referencing PPS 1 in place of PPS 0. The current
    // picture is already complete when that next PH first appears.
    let next = edited(&units[5], |v| v[0] = (v[0] & 0xf8) | 2);
    assert_eq!(next.picture_header().unwrap().ph_pic_parameter_set_id, 1);
    let ready = assembler.finish_before(&next).unwrap().unwrap();
    assert_eq!(ready.units().last().unwrap().1, 6);
    assert!(ready.is_random_access());
    assert!(assembler.finish_before(&next).unwrap().is_none());
    assert!(matches!(
        assembler.push(next, 7),
        Err(VvcCodecError::MissingParameterSet { kind: "PPS", id: 1 })
    ));
    assert!(assembler.finish().unwrap().is_none());
}

#[test]
fn application_nals_keep_their_sources_and_follow_the_picture_order_rules() {
    use VvcNaluType::*;
    let nals = vtm();
    let mut state = VvcAccessUnitAssembler::default();
    for (i, nal) in nals[..7].iter().enumerate() {
        assert!(state.push(nal.clone(), i).unwrap().is_none());
    }
    for kind in [Unspec28, Unspec29, Unspec30, Unspec31] {
        let mut stream = state.clone();
        let next = nal(kind, &[0x80]);
        let prefix = stream.finish_before(&next).unwrap();
        if matches!(kind, Unspec28 | Unspec29) {
            let au = prefix.unwrap();
            assert!(au.is_random_access());
            assert!(au.units().iter().map(|(_, i)| *i).eq(0..7));
            assert!(stream.finish_before(&next).unwrap().is_none());
        } else {
            assert!(prefix.is_none());
        }
        assert!(stream.push(next.clone(), 7).unwrap().is_none());
        let before = matches!(kind, Unspec28 | Unspec29);
        if before {
            stream.push(nals[8].clone(), 8).unwrap();
        } else {
            assert!(
                VvcAccessUnitAssembler::default()
                    .push(next.clone(), ())
                    .is_err()
            );
        }
        let au = stream.finish().unwrap().unwrap();
        assert_eq!(au.units()[if before { 0 } else { 7 }], (next.clone(), 7));
        assert_eq!(au.slices().len(), 1);
        assert_eq!(au.config().sps(), &nals[1]);
        let mut grid = two_slices();
        grid.insert(4, next);
        assert_eq!(
            VvcAccessUnit::try_new(None, grid).unwrap().slices().len(),
            2
        );
    }
}

#[test]
fn future_headers_and_reserved_aps_never_split_or_mutate_a_picture() {
    let nals = vtm();
    let clean = VvcAccessUnit::try_new(None, nals[..7].to_vec()).unwrap();
    let future = [
        &[0x40, 0xa1, 0x80][..], // AUD with a future header
        &[56, 0x41, 0x80],       // IDR in a reserved layer
        &[0, 0x21, 0x80],        // reserved VCL
        &[0, 0xd1, 0x80],        // reserved non-VCL
        &[0, 0x89, 0xff, 0x20],  // reserved prefix APS
        &[0, 0x91, 0xe0, 0x20],  // reserved suffix APS
    ];
    let mut stream = VvcAccessUnitAssembler::default();
    for (i, nal) in nals[..7].iter().enumerate() {
        stream.push(nal.clone(), i).unwrap();
        for raw in future {
            let ignored = VvcNalUnit::decode_exact(raw).unwrap();
            assert!(ignored.must_discard());
            assert!(stream.finish_before(&ignored).unwrap().is_none());
            assert!(stream.push(ignored, usize::MAX).unwrap().is_none());
        }
    }
    let actual = stream.finish().unwrap().unwrap();
    assert!(actual.units().iter().map(|(_, id)| *id).eq(0..7));
    assert_eq!(actual.without_sources(), clean);
    assert!(stream.push(nals[8].clone(), 8).unwrap().is_none());
    assert!(stream.finish().unwrap().is_some());
}

#[test]
fn same_id_pps_replacement_cannot_retroactively_change_an_earlier_picture() {
    let nals = vtm();
    let mut assembler = VvcAccessUnitAssembler::default();
    for n in &nals[..7] {
        assembler.push(n.clone(), ()).unwrap();
    }
    // pps_cabac_init_present_flag, NAL bit 60. Unused by the IDR.
    let replacement = edited(&nals[2], |bytes| bytes[5] ^= 0x08);
    let first = assembler.push(replacement.clone(), ()).unwrap().unwrap();
    assert!(first.config().picture().pps_cabac_init_present_flag);
    assembler.push(nals[5].clone(), ()).unwrap();
    let second = assembler.finish().unwrap().unwrap();
    assert_eq!(first.config().pps(), &nals[2]);
    assert_eq!(second.config().pps(), &replacement);
    assert!(!second.config().picture().pps_cabac_init_present_flag);
    let wrong_sps = edited(&nals[2], |bytes| bytes[1] |= 0x40);
    assert!(VvcConfig::try_new(None, nals[1].clone(), wrong_sps.clone()).is_err());
    assert!(matches!(
        VvcAccessUnit::try_new(
            Some(second.config().clone()),
            vec![wrong_sps, nals[5].clone()]
        ),
        Err(VvcCodecError::MissingParameterSet { kind: "SPS", id: 1 })
    ));
}

// Replace the VTM SPS from NAL bit 888. Its timing-present flag is at
// bit 895, and num_units_in_tick immediately follows at bit 896.
fn with_timing(sps: &VvcNalUnit, tick: u32, scale: u32, schedules: &[u8]) -> VvcNalUnit {
    use wire_codec::ebsp::{rbsp_vec_to_ebsp_bytes, unescape_ebsp_to_rbsp};
    let mut prefix = unescape_ebsp_to_rbsp(sps.payload()).into_owned();
    assert_eq!(prefix.split_off(109), [0x88, 0x10]);
    prefix.push(0x89);
    prefix.extend(tick.to_be_bytes());
    prefix.extend(scale.to_be_bytes());
    prefix.extend_from_slice(schedules);
    VvcNalUnit::try_new(sps.header(), rbsp_vec_to_ebsp_bytes(prefix)).unwrap()
}

#[test]
fn single_layer_sps_retains_hrd_clocks_and_both_du_schedule_tables() {
    // Two CPBs per NAL and VCL table. Independently checked with FFmpeg
    // trace_headers and decoded to the same three frame hashes as VTM.
    let mut schedules = [
        0xf0, 0xd2, 0x34, 0x58, 0xa0, 0x0c, 0x88, 0x3d, 0x0a, 0xc5, 0x80, 0x64, 0x01, 0x98, 0x5a,
        0x28, 0x03, 0x22, 0x0f, 0x42, 0xb1, 0x60, 0x19, 0x00, 0x66, 0x16, 0x88,
    ];
    let mut units = vtm()[..7].to_vec();
    let original = units[1].clone();
    units[1] = with_timing(&original, 1001, 30000, &schedules);
    let au = VvcAccessUnit::try_new(None, units).unwrap();
    assert!(au.is_random_access());
    let cfg = au.config();
    let timing = cfg.sequence().timing_hrd.as_ref().unwrap();
    assert_eq!(timing.general.num_units_in_tick, 1001);
    assert_eq!(timing.general.time_scale, 30000);
    assert_eq!(timing.general.tick_divisor_minus2, Some(13));
    assert_eq!(timing.general.cpb_size_du_scale, Some(4));
    assert_eq!(timing.sps_sublayer_cpb_params_present_flag, None);
    assert_eq!(timing.sublayers.len(), 1);
    let base = &timing.sublayers[0];
    assert_eq!(base.elemental_duration_in_tc_minus1, Some(0));
    assert_eq!(base.nal_schedules, base.vcl_schedules);
    assert_eq!(base.nal_schedules.len(), 2);
    assert_eq!(base.nal_schedules[1].bit_rate_value_minus1, 10);
    assert_eq!(base.nal_schedules[1].cpb_size_value_minus1, 399);
    assert_eq!(base.nal_schedules[1].cpb_size_du_value_minus1, Some(50));
    assert_eq!(base.nal_schedules[1].bit_rate_du_value_minus1, Some(21));
    assert!(base.nal_schedules[1].cbr_flag);
    let parsed = VvcSequenceHeader::inspect_bytes(cfg.sps().payload().clone());
    assert_eq!(&parsed.parsed.unwrap(), cfg.sequence());
    assert_coverage(&parsed.tree, cfg.sps().payload().len());
    let tick = parsed
        .tree
        .find_by_path("rbsp.sps_timing_hrd.general_timing_hrd_parameters.num_units_in_tick")
        .unwrap();
    assert_eq!(tick.span.start.to_wire_bits(), 896 - 16);
    assert_eq!((tick.span.wire_bits(), tick.span.effective_bits), (40, 32));
    assert_eq!(
        parsed.tree.node_at_bit(tick.span.start),
        BitHit::Node(tick.id)
    );
    schedules[10] = 0; // The second NAL CPB rate would equal the first.
    let bad = with_timing(&original, 1001, 30000, &schedules);
    assert!(matches!(
        VvcConfig::try_new(None, bad, cfg.pps().clone()),
        Err(VvcCodecError::InvalidField {
            field: "bit_rate_value_minus1",
            ..
        })
    ));
}

#[test]
fn timing_only_and_low_delay_hrd_distinguish_inferred_and_present_fields() {
    let nals = vtm();
    let sps = &nals[1];
    let fixed = with_timing(sps, 1, 25, &[0x31]);
    let timing = VvcSequenceHeader::inspect_bytes(fixed.payload().clone())
        .parsed
        .unwrap()
        .timing_hrd
        .unwrap();
    assert_eq!(timing.general.bit_rate_scale, None);
    assert_eq!(timing.sublayers[0].elemental_duration_in_tc_minus1, Some(0));
    assert!(timing.sublayers[0].nal_schedules.is_empty());
    let delayed = with_timing(sps, 1, 25, &[0x80, 0x09, 0xc2]);
    let timing = VvcSequenceHeader::inspect_bytes(delayed.payload().clone())
        .parsed
        .unwrap()
        .timing_hrd
        .unwrap();
    let base = &timing.sublayers[0];
    assert_eq!(base.fixed_pic_rate_within_cvs_flag, Some(false));
    assert_eq!(base.low_delay_hrd_flag, Some(true));
    assert_eq!(base.nal_schedules.len(), 1);
    assert!(base.vcl_schedules.is_empty());
    for bad in [
        with_timing(sps, 0, 25, &[0x31]),
        with_timing(sps, 1, 0, &[0x31]),
        with_timing(sps, 1, 25, &[0x01]), // Neither HRD nor fixed timing.
        with_timing(sps, 1, 25, &[0x80, 0, 0x42, 0x20]), // 33 CPBs.
        with_timing(sps, 1, 25, &[0x20, 2, 0, 0x44]), // Duration exceeds 2048.
    ] {
        let bytes = bad.payload().clone();
        let report = VvcSequenceHeader::inspect_bytes(bytes.clone());
        let err = VvcSequenceHeader::decode_wire(&mut ByteReader::from_bytes(bytes)).unwrap_err();
        assert_eq!(report.parsed.unwrap_err().to_string(), err.to_string());
        assert!(!report.tree.diagnostics.is_empty());
    }
}

fn linked_sps(sps: &VvcNalUnit, inter_layer: bool) -> VvcNalUnit {
    use wire_codec::{BitRead, BitWrite, MsbBitWriter, RbspBitReader};

    // In this VTM vector sps_idr_rpl_present_flag starts at NAL bit 236.
    // A nonzero VPS ID inserts sps_inter_layer_prediction_enabled_flag
    // immediately before it (§7.3.2.4). Keep all other syntax unchanged.
    let mut source = RbspBitReader::new(sps.payload().as_ref());
    let mut writer = MsbBitWriter::new();
    assert_eq!(source.read_bits(8).unwrap(), 0);
    writer.write_bits(8, 1).unwrap();
    while writer.bits_written() < 236 - 16 {
        writer.write_bit(source.read_bit().unwrap());
    }
    writer.write_bit(inter_layer);
    while source.more_rbsp_data() {
        writer.write_bit(source.read_bit().unwrap());
    }
    writer.write_rbsp_trailing_bits();
    VvcNalUnit::try_new(sps.header(), writer.into_ebsp_bytes()).unwrap()
}

#[test]
fn explicit_single_layer_vps_binds_only_its_own_sps() {
    let mut units = vtm()[..7].to_vec();
    let vps = nal(
        VvcNaluType::VpsNut,
        &[0x10, 0, 0, 3, 2, 0x33, 0x80, 0, 0x40],
    );
    // This previously unsupported bit enables the ILRP syntax, but the
    // one-layer VPS cannot provide even one direct reference layer.
    assert!(
        VvcConfig::try_new(
            Some(vps.clone()),
            linked_sps(&units[1], true),
            units[2].clone()
        )
        .is_err()
    );
    let sps = linked_sps(&units[1], false);
    let different_level = edited(&vps, |v| v[5] ^= 1);
    assert!(matches!(
        VvcConfig::try_new(Some(different_level), sps.clone(), units[2].clone()),
        Err(VvcCodecError::InvalidPicture {
            reason: "VPS and SPS profile-tier-level differ"
        })
    ));
    let multilayer = nal(VvcNaluType::VpsNut, video::EACH);
    assert!(matches!(
        VvcConfig::try_new(Some(multilayer), sps.clone(), units[2].clone()),
        Err(VvcCodecError::InvalidPicture {
            reason: "VPS and SPS profile-tier-level differ"
        })
    ));
    let config = VvcConfig::try_new(Some(vps.clone()), sps.clone(), units[2].clone()).unwrap();
    assert_eq!(config.vps(), Some(&vps));
    assert_eq!(
        config.sequence().sps_inter_layer_prediction_enabled_flag,
        Some(false)
    );
    units[1] = sps;
    units.insert(1, vps);
    let picture = VvcAccessUnit::try_new(None, units.clone()).unwrap();
    assert!(picture.is_random_access());
    assert_eq!(picture.config().vps(), config.vps());
    units[1] = edited(&units[1], |v| v[0] = 0x20);
    assert!(matches!(
        VvcAccessUnit::try_new(None, units),
        Err(VvcCodecError::MissingParameterSet { kind: "VPS", id: 1 })
    ));
}

#[test]
fn malformed_or_unsupported_configuration_cannot_activate() {
    let nals = vtm();
    let (sps, pps) = (&nals[1], &nals[2]);
    let sps_with_vps = edited(sps, |bytes| bytes[0] |= 1);
    assert!(matches!(
        VvcConfig::try_new(None, sps_with_vps.clone(), pps.clone()),
        Err(VvcCodecError::MissingParameterSet { kind: "VPS", id: 1 })
    ));
    let vps = nal(
        VvcNaluType::VpsNut,
        &[0x10, 0, 0, 3, 2, 0x33, 0x80, 0, 0x40],
    );
    let parsed = VvcVideoParameters::inspect_bytes(vps.payload().clone());
    assert_eq!(parsed.parsed.unwrap().prefix.vps_video_parameter_set_id, 1);
    assert_coverage(&parsed.tree, vps.payload().len());
    assert!(VvcConfig::try_new(Some(vps), sps.clone(), pps.clone()).is_err());
    let mixed = edited(pps, |bytes| bytes[1] |= 0x20);
    assert!(matches!(
        VvcConfig::try_new(None, sps.clone(), mixed),
        Err(VvcCodecError::InvalidField {
            field: "pps_mixed_nalu_types_in_pic_flag",
            value: 1,
        })
    ));
    let other_layer = VvcNaluHeader {
        nuh_layer_id: VvcLayerId::try_from(1).unwrap(),
        ..pps.header()
    };
    let other = VvcNalUnit::try_new(other_layer, pps.payload().clone()).unwrap();
    assert!(matches!(
        VvcConfig::try_new(None, sps.clone(), other),
        Err(VvcCodecError::InvalidPicture {
            reason: "parameter sets outside referencing layer's OLSs"
        })
    ));
    for at in 1..=4 {
        let mut units = nals[..7].to_vec();
        let original = &nals[at];
        let reduced = VvcNalUnit::try_new(
            original.header(),
            original.payload().slice(..original.payload().len() - 1),
        )
        .unwrap();
        units[at] = reduced;
        assert!(
            VvcAccessUnit::try_new(None, units).is_err(),
            "parameter set {at}"
        );
    }
}

// A standalone PH with two rectangular horizontal slices, each containing
// two tiles. The header vectors were checked independently with FFmpeg's
// trace_headers. The synthetic CABAC suffixes are only framing test data.
fn two_slices() -> Vec<VvcNalUnit> {
    use VvcNaluType::*;
    let sps = edited(&vtm()[1], |bytes| {
        bytes[1] = 0x0b; // 64-sample CTUs
        bytes[6] |= 0x80; // enable GDR
        bytes[18] &= 0xef; // inter binary tree size adjusted to CTU size
    });
    vec![
        sps,
        nal(
            PpsNut,
            &[0, 0, 0x20, 0x40, 0xc2, 0x07, 0xd2, 0x53, 0x08, 0x01],
        ),
        nal(PhNut, &[0x88, 0x01, 0x80]),
        nal(IdrNLp, &[0x09, 0xe0, 0xab, 0xcd, 0xef, 0x80]),
        nal(IdrNLp, &[0x49, 0xe0, 0xef, 0xab, 0xcd, 0x80]),
    ]
}

#[test]
fn qp_subdivision_is_bounded_by_the_active_slice_partition_constraints() {
    let units = two_slices();
    let pps = edited(&units[1], |bytes| bytes[8] |= 0x04);
    let cfg = VvcConfig::try_new(None, units[0].clone(), pps).unwrap();
    // CTU log2 = 6, minimum luma QT log2 = 3, maximum MTT depth = 3.
    // Both bounds are 2 * (6 - 3 + 3) = 12 in this SPS.
    for (field, valid, invalid) in [
        (
            "ph_cu_qp_delta_subdiv_intra_slice",
            &[0x88, 0x00, 0x37][..],
            &[0x88, 0x00, 0x3b][..],
        ),
        (
            "ph_cu_qp_delta_subdiv_inter_slice",
            &[0x28, 0x00, 0x34, 0x30][..],
            &[0x28, 0x00, 0x38, 0x30][..],
        ),
    ] {
        let valid = Bytes::copy_from_slice(valid);
        let report = VvcPictureHeader::inspect_bytes_with(valid.clone(), &cfg);
        let ph = report.parsed.unwrap();
        assert_eq!(
            VvcPictureHeader::decode_wire_with(&mut ByteReader::from_bytes(valid.clone()), &cfg,)
                .unwrap(),
            ph
        );
        assert_eq!(
            ph.ph_cu_qp_delta_subdiv_intra_slice
                .or(ph.ph_cu_qp_delta_subdiv_inter_slice),
            Some(12)
        );
        assert_coverage(&report.tree, valid.len());
        let data = Bytes::copy_from_slice(invalid);
        let mut plain = ByteReader::from_bytes(data.clone());
        let err = VvcPictureHeader::decode_wire_with(&mut plain, &cfg).unwrap_err();
        let report = VvcPictureHeader::inspect_bytes_with(data, &cfg);
        assert_eq!(err.to_string(), report.parsed.unwrap_err().to_string());
        assert!(matches!(err, VvcCodecError::InvalidField { field: f, value: 13 } if f == field));
        let node = report.tree.find_by_path(&format!("rbsp.{field}")).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.span.start, BitPos::new(1, 7));
        assert_eq!(node.span.end, BitPos::new(2, 6));
    }
}

#[test]
fn referenced_lmcs_widths_and_pivots_use_the_active_sequence_bit_depth() {
    use VvcNaluType::PrefixApsNut;
    // 10-bit sequence, OrgCW = 64. One active bin can have width 8..=511.
    let mut units = vtm()[..7].to_vec();
    for bytes in [
        &[0x20, 0x42, 0x06, 0xe2, 0x80][..], // width 8
        &[0x20, 0x42, 0x02, 0x77, 0xe4],     // width 511
        &[0x20, 0x47, 0x9b, 0x7d, 0x34],     // pivots 0, 9, 32
    ] {
        units[3] = nal(PrefixApsNut, bytes);
        VvcAccessUnit::try_new(None, units.clone()).unwrap();
    }
    // A stored but unreferenced APS must not fail the picture.
    units.insert(4, nal(PrefixApsNut, &[0x21, 0x70, 0x00, 0x04]));
    VvcAccessUnit::try_new(None, units.clone()).unwrap();
    for bytes in [
        &[0x20, 0x42, 0x06, 0xe6, 0x80][..], // width 7
        &[0x20, 0x42, 0x02, 0x78, 0x04],     // width 512
        &[0x20, 0xc2, 0x06, 0xe2, 0x68],     // width 8 plus chroma offset -1
        &[0x20, 0x47, 0x9b, 0x7e, 0xf4],     // pivots 0, 9, 18
        &[0x20, 0x70, 0x00, 0x04],           // 16 * 64 exceeds 1023
    ] {
        units[3] = nal(PrefixApsNut, bytes);
        assert!(
            matches!(VvcAccessUnit::try_new(None, units.clone()),
            Err(VvcCodecError::InvalidPicture { reason }) if reason.contains("LMCS")),
            "{bytes:x?}"
        );
    }
}

#[test]
fn scaling_list_chroma_must_match_the_referencing_sequence() {
    let mut units = vtm()[..7].to_vec();
    for (bytes, valid) in [
        (&[0x40, 0x7f, 0xff, 0xe8][..], false),
        (&[0x40, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfd][..], true),
    ] {
        units.insert(4, nal(VvcNaluType::PrefixApsNut, bytes));
        let au = VvcAccessUnit::try_new(None, units.clone()).unwrap();
        assert_eq!(
            au.config()
                .require_aps(crate::VvcApsType::Scaling, 0, 0, None)
                .is_ok(),
            valid
        );
        units.remove(4);
    }
}

#[test]
fn separate_picture_header_requires_a_complete_ordered_slice_grid() {
    let units = two_slices();
    let au = VvcAccessUnit::try_new(None, units.clone()).unwrap();
    assert!(au.is_random_access());
    assert_eq!(au.slices().len(), 2);
    assert_eq!(au.slices()[0].sh_slice_address, Some(0));
    assert_eq!(au.slices()[1].sh_slice_address, Some(1));
    assert_eq!(au.slices()[1].controls.sh_entry_point_offset_minus1, [1]);
    assert_eq!(au.config().picture().address_count(), 2);
    assert!(
        matches!(au.make_aud().unwrap().syntax(), VvcSyntax::Aud(a) if a.aud_pic_type == VvcAudPicType::I && a.aud_irap_or_gdr_flag)
    );
    let ph = VvcPictureHeader::inspect_bytes_with(units[2].payload().clone(), au.config());
    assert_eq!(ph.parsed.unwrap(), *au.picture_header());
    assert_coverage(&ph.tree, units[2].payload().len());
    let slice = VvcSliceHeader::inspect_bytes_with(
        units[4].payload().clone(),
        VvcSliceContext {
            config: au.config(),
            picture_header: Some(au.picture_header()),
            kind: VvcNaluType::IdrNLp,
            temporal_id: 0,
        },
    );
    let node = slice
        .tree
        .find_by_path("ebsp.rbsp.sh_slice_address")
        .unwrap();
    assert_eq!(node.desc.semantics.domain, Some(ValueDomain::Contextual));
    assert_eq!(node.span.start, BitPos::new(0, 1));
    assert_eq!(
        slice.tree.node_at_bit(node.span.start),
        BitHit::Node(node.id)
    );
    assert_coverage(&slice.tree, units[4].payload().len());
    for bad in [
        vec![0, 1, 2, 3],
        vec![0, 1, 2, 4],
        vec![0, 1, 2, 3, 3],
        vec![0, 1, 2, 4, 3],
        vec![0, 1, 3, 4],
        vec![0, 1, 2, 2, 3, 4],
        vec![0, 1, 2, 3, 4, 4],
    ] {
        assert!(
            VvcAccessUnit::try_new(None, bad.iter().map(|&i| units[i].clone()).collect()).is_err(),
            "{bad:?}"
        );
    }
    for header in [
        VvcNaluHeader {
            nuh_temporal_id_plus1: VvcTemporalIdPlus1::TID1,
            ..VvcNaluHeader::new(VvcNaluType::TrailNut)
        },
        VvcNaluHeader {
            nuh_layer_id: VvcLayerId::try_from(1).unwrap(),
            ..units[4].header()
        },
        VvcNaluHeader::new(VvcNaluType::IdrWRadl),
    ] {
        let mut broken = units.clone();
        broken[4] = VvcNalUnit::try_new(header, units[4].payload().clone()).unwrap();
        assert!(VvcAccessUnit::try_new(None, broken).is_err());
    }
}

#[test]
fn slice_entry_points_are_bounded_in_the_escaped_byte_domain() {
    let mut units = two_slices();
    // sh_entry_offset_len_minus1 = 2, sh_entry_point_offset_minus1 = 5.
    // At byte six there are two bytes left only for the escaped payload.
    units[4] = nal(
        VvcNaluType::IdrNLp,
        &[0x49, 0x76, 0, 0, 3, 0, 0, 3, 1, 0x80],
    );
    let au = VvcAccessUnit::try_new(None, units.clone()).unwrap();
    assert_eq!(au.slices()[1].controls.sh_entry_point_offset_minus1, [5]);
    assert_eq!(au.slices()[1].unparsed_rbsp_bits, 48);
    let ctx = VvcSliceContext {
        config: au.config(),
        picture_header: Some(au.picture_header()),
        kind: VvcNaluType::IdrNLp,
        temporal_id: 0,
    };
    let escaped = VvcSliceHeader::inspect_bytes_with(units[4].payload().clone(), ctx);
    assert_eq!(&escaped.parsed.unwrap(), &au.slices()[1]);
    assert_coverage(&escaped.tree, units[4].payload().len());
    // The entry ends at bit 14. Alignment occupies bits 14 and 15
    // before the two escaped entropy subsets.
    for (bit, field) in [
        (14, VvcSliceControls::F.byte_alignment_bit_equal_to_one),
        (15, VvcSliceControls::F.byte_alignment_bit_equal_to_zero),
    ] {
        let path = format!("ebsp.rbsp.slice_controls.{}", field.descriptor().name);
        let valid = escaped.tree.find_by_path(&path).unwrap();
        assert_eq!(valid.desc, field.descriptor());
        assert_eq!(
            (valid.span.start.to_wire_bits(), valid.span.effective_bits),
            (bit, 1)
        );
        let broken = edited(&units[4], |bytes| bytes[1] ^= 1 << (15 - bit));
        let mut plain = ByteReader::from_bytes(broken.payload().clone());
        let error = VvcSliceHeader::decode_wire_with(&mut plain, ctx).unwrap_err();
        let (report, rest) = VvcSliceHeader::inspect_prefix_with(broken.payload().clone(), ctx);
        assert_eq!(plain.remaining(), rest.len());
        assert_eq!(report.parsed.unwrap_err().to_string(), error.to_string());
        let bad = report.tree.find_by_path(&path).unwrap();
        assert_eq!(bad.span, valid.span);
        assert_eq!(bad.status, NodeStatus::Invalid);
        assert_eq!(
            report.tree.node_at_bit(bad.span.start),
            BitHit::Node(bad.id)
        );
        assert!(
            report
                .tree
                .diagnostics
                .iter()
                .any(|d| d.node_id == bad.id && d.span == bad.span)
        );
    }
    units[4] = nal(VvcNaluType::IdrNLp, &[0x49, 0x76, 1, 2, 3, 4, 1, 0x80]);
    let bad = VvcSliceHeader::inspect_bytes_with(units[4].payload().clone(), ctx);
    let error = VvcAccessUnit::try_new(None, units).unwrap_err();
    assert_eq!(bad.parsed.unwrap_err().to_string(), error.to_string());
    let offset = bad
        .tree
        .find_by_path("ebsp.rbsp.slice_controls.entry[0].sh_entry_point_offset_minus1")
        .unwrap();
    assert_eq!(offset.value, SyntaxValue::UInt(5));
    assert_eq!(offset.span.start.to_wire_bits(), 11);
    assert_eq!(offset.span.end.to_wire_bits(), 14);
    assert_eq!(offset.status, NodeStatus::Invalid);
    assert_eq!(
        bad.tree.node_at_bit(offset.span.start),
        BitHit::Node(offset.id)
    );
    assert!(
        bad.tree
            .diagnostics
            .iter()
            .any(|d| d.node_id == offset.id && d.span == offset.span)
    );
}

#[test]
fn each_tile_needs_its_own_cabac_initialization_before_zero_words() {
    use VvcNaluType::IdrNLp;
    let mut units = two_slices();
    let au = VvcAccessUnit::try_new(None, units.clone()).unwrap();
    let ctx = VvcSliceContext {
        config: au.config(),
        picture_header: Some(au.picture_header()),
        kind: IdrNLp,
        temporal_id: 0,
    };
    for payload in [
        // One byte for the first or the last tile.
        &[0x49, 0xa0, 0xef, 0xab, 0x80][..],
        &[0x49, 0xe0, 0xef, 0xab, 0x80],
        // The second tile cannot initialize from cabac_zero_word or its escape.
        &[0x49, 0xe0, 0xef, 0xab, 0, 0, 3],
        &[0x49, 0xe0, 0xef, 0xab, 0x80, 0, 0, 3],
        &[0x49, 0xe0, 0xef, 0xab, 0, 0, 3, 0, 0, 3],
    ] {
        units[4] = nal(IdrNLp, payload);
        let mut plain = ByteReader::from_bytes(units[4].payload().clone());
        let error = VvcSliceHeader::decode_wire_with(&mut plain, ctx).unwrap_err();
        let (bad, rest) = VvcSliceHeader::inspect_prefix_with(units[4].payload().clone(), ctx);
        assert_eq!(plain.remaining(), rest.len());
        assert_eq!(bad.parsed.unwrap_err().to_string(), error.to_string());
        assert!(!bad.tree.diagnostics.is_empty());
        assert_eq!(
            VvcAccessUnit::try_new(None, units.clone())
                .unwrap_err()
                .to_string(),
            error.to_string()
        );
    }
    // §9.3.4.3.5 permits the last bit read by CABAC to be the stop bit.
    // It can be the ninth bit, even with two zero words following it.
    units[4] = nal(
        IdrNLp,
        &[0x49, 0xe0, 0xef, 0xab, 0xcd, 0x80, 0, 0, 3, 0, 0, 3],
    );
    let good = VvcSliceHeader::inspect_bytes_with(units[4].payload().clone(), ctx);
    assert_coverage(&good.tree, units[4].payload().len());
    let unit = VvcAccessUnit::try_new(None, units).unwrap();
    assert_eq!(&good.parsed.unwrap(), &unit.slices()[1]);
    assert_eq!(unit.slices()[1].unparsed_rbsp_bits, 64);
}

fn two_slice_refresh(kind: VvcNaluType) -> Vec<VvcNalUnit> {
    let mut units = two_slices();
    // Same layout and PPS as the preceding IDR, with POC LSB 1.
    units[2] = if kind == VvcNaluType::GdrNut {
        nal(VvcNaluType::PhNut, &[0xa8, 0x0b, 0x30])
    } else {
        nal(VvcNaluType::PhNut, &[0x88, 0x09, 0x80])
    };
    // Two empty inline reference lists precede sh_qp_delta.
    units[3] = nal(kind, &[0x07, 0x3c, 0xab, 0xcd, 0xef, 0x80]);
    units[4] = nal(kind, &[0x47, 0x3c, 0xab, 0xcd, 0xef, 0x80]);
    units
}

#[test]
fn cra_and_gdr_have_distinct_refresh_signals_without_independent_start() {
    for (kind, refresh) in [
        (VvcNaluType::CraNut, VvcRandomAccess::Cra),
        (VvcNaluType::GdrNut, VvcRandomAccess::Gdr),
    ] {
        let au = VvcAccessUnit::try_new(None, two_slice_refresh(kind)).unwrap();
        assert_eq!(au.picture_header().ph_pic_order_cnt_lsb, 1);
        assert_eq!(au.slices()[0].controls.sh_entry_point_offset_minus1, [1]);
        assert_eq!(au.random_access(), refresh);
        assert!(!au.is_random_access());
        assert_eq!(
            au.picture_header().ph_recovery_poc_cnt,
            (refresh == VvcRandomAccess::Gdr).then_some(2)
        );
    }
}

#[test]
fn in_stream_cra_and_gdr_preserve_clvs_constraints_until_eos() {
    use VvcNaluType::*;
    let mut first = two_slices();
    // Change only sps_gdr_enabled_flag, retaining the same SPS identifier.
    first[0] = edited(&first[0], |v| v[6] &= 0x7f);
    let mut state = VvcAccessUnitAssembler::default();
    for unit in first {
        state.push(unit, ()).unwrap();
    }
    let mut eos = state.clone();
    eos.push(nal(EosNut, &[]), ()).unwrap();
    eos.finish().unwrap().unwrap();
    let idr = state.finish().unwrap().unwrap();
    assert_eq!(idr.picture_header().ph_pic_order_cnt_lsb, 0);
    assert!(!idr.config().sequence().prefix.sps_gdr_enabled_flag);
    let feed = |mut stream: VvcAccessUnitAssembler, units: Vec<VvcNalUnit>| {
        for unit in units {
            assert!(stream.push(unit, ())?.is_none());
        }
        stream.finish()
    };
    for kind in [CraNut, GdrNut] {
        let units = two_slice_refresh(kind);
        assert_eq!(
            units[0].parameter_set_id(),
            idr.config().sps().parameter_set_id()
        );
        let after_eos = feed(eos.clone(), units.clone()).unwrap().unwrap();
        assert_eq!(after_eos.picture_header().ph_pic_order_cnt_lsb, 1);
        assert!(after_eos.config().sequence().prefix.sps_gdr_enabled_flag);
        assert!(matches!(
            feed(state.clone(), units.clone()),
            Err(VvcCodecError::InvalidPicture {
                reason: "PH placement or sequence parameters changed mid-sequence"
            })
        ));
        let mut same = VvcAccessUnitAssembler::default();
        for unit in two_slices() {
            same.push(unit, ()).unwrap();
        }
        same.finish().unwrap().unwrap();
        assert_eq!(
            feed(same, units).unwrap().unwrap().config(),
            after_eos.config()
        );
    }
    assert!(
        feed(state, two_slices())
            .unwrap()
            .unwrap()
            .is_random_access()
    );
}

#[test]
fn aud_order_and_end_markers_follow_the_picture_boundary() {
    use VvcNaluType::*;
    let nals = vtm();
    let mut units = nals[..7].to_vec();
    units[0] = nals[7].clone();
    assert!(VvcAccessUnit::try_new(None, units).is_err());
    let mut units = nals[..7].to_vec();
    units.insert(1, nals[0].clone());
    assert!(VvcAccessUnit::try_new(None, units).is_err());
    let mut assembler = VvcAccessUnitAssembler::default();
    for n in &nals[..7] {
        assembler.push(n.clone(), ()).unwrap();
    }
    assembler.push(nal(EosNut, &[]), ()).unwrap();
    let au = assembler.finish().unwrap().unwrap();
    assert_eq!(au.units().last().unwrap().0.header().nal_unit_type, EosNut);
    assert!(assembler.push(nals[8].clone(), ()).is_err());
    let mut assembler = VvcAccessUnitAssembler::with_config(au.config().clone());
    assembler.push(nals[5].clone(), ()).unwrap();
    assembler.push(nal(EobNut, &[]), ()).unwrap();
    assembler.finish().unwrap().unwrap();
    assert!(assembler.push(nals[0].clone(), ()).is_err());
}

#[test]
fn pps_crop_uses_the_actual_picture_size_and_chroma_units() {
    let original = &vtm()[1];
    // sps_res_change_in_clvs_allowed_flag is NAL bit 66.
    let sps = edited(original, |payload| payload[6] |= 0x20);
    let cropped = nal(
        VvcNaluType::PpsNut,
        &[0, 0, 0x41, 0x02, 0x0e, 0xa8, 0x98, 0x40, 0x80],
    );
    let config = VvcConfig::try_new(None, sps.clone(), cropped.clone()).unwrap();
    assert_eq!((config.width(), config.height()), (62, 62));
    assert_eq!(config.reference_geometry().coded_size(), (64, 64));
    assert_eq!(config.reference_geometry().window_size(), [62, 62]);
    let report =
        VvcPictureParameters::inspect_bytes_with(cropped.payload().clone(), config.sequence());
    assert_eq!(&report.parsed.unwrap(), config.picture());
    assert_coverage(&report.tree, cropped.payload().len());
    assert!(VvcConfig::try_new(None, original.clone(), cropped).is_err());
    let empty = nal(
        VvcNaluType::PpsNut,
        &[0, 0, 0x41, 0x02, 0x0e, 0x08, 0x68, 0x98, 0x40, 0x80],
    );
    assert!(VvcConfig::try_new(None, sps, empty).is_err());
}

#[test]
fn repeated_parameter_sets_must_agree_and_aps_order_does_not_change_configuration() {
    let nals = vtm();
    let first = VvcAccessUnit::try_new(None, nals[..7].to_vec()).unwrap();
    let mut reordered = nals[..7].to_vec();
    reordered.swap(3, 4);
    reordered.insert(1, nals[1].clone());
    let repeated = VvcAccessUnit::try_new(None, reordered).unwrap();
    assert_eq!(repeated.config(), first.config());
    let mut conflicting = nals[..7].to_vec();
    conflicting.insert(3, edited(&nals[2], |payload| payload[5] ^= 0x08));
    assert!(matches!(
        VvcAccessUnit::try_new(None, conflicting),
        Err(VvcCodecError::InvalidPicture { .. })
    ));
}

#[test]
fn suffix_aps_is_available_only_to_later_pictures() {
    let nals = vtm();
    let suffix = VvcNalUnit::try_new(
        VvcNaluHeader::new(VvcNaluType::SuffixApsNut),
        nals[3].payload().clone(),
    )
    .unwrap();
    let mut too_late = nals[..7].to_vec();
    too_late.remove(3);
    too_late.push(suffix.clone());
    assert!(matches!(
        VvcAccessUnit::try_new(None, too_late),
        Err(VvcCodecError::MissingParameterSet {
            kind: "LMCS APS",
            id: 0
        })
    ));
    let mut state = VvcAccessUnitAssembler::default();
    for n in &nals[..7] {
        state.push(n.clone(), ()).unwrap();
    }
    state.push(suffix.clone(), ()).unwrap();
    let first = state.finish().unwrap().unwrap();
    assert!(first.config().aps().contains(&nals[3]));
    assert!(!first.config().aps().contains(&suffix));
    let after = first.config_after_picture().unwrap();
    assert!(after.aps().contains(&suffix));
    assert!(first.required_suffix_aps().next().is_none());
    assert!(first.config().same_base_sets(&after));
    assert_ne!(first.config(), &after);
    let mut idr = nals[..7].to_vec();
    idr.remove(3);
    let dependent = VvcAccessUnit::try_new(Some(after.clone()), idr).unwrap();
    assert!(dependent.is_random_access());
    assert!(dependent.required_suffix_aps().eq([&suffix]));
    let fresh = VvcAccessUnit::try_new(Some(after.clone()), nals[..7].to_vec()).unwrap();
    assert!(fresh.required_suffix_aps().next().is_none());
    assert!(fresh.can_start_stream());
    assert!(!dependent.can_start_stream());
    // Same embedded IDR with ph_gdr_or_irap_pic_flag cleared, the
    // inferred GDR flag omitted and SH byte alignment adjusted.
    let mut bare = dependent.clone().into_nals();
    bare[4] = edited(&bare[4], |p| {
        p[..6].copy_from_slice(&[0x88, 4, 0xa9, 0xe0, 0x37, 0xc0])
    });
    let bare = VvcAccessUnit::try_new(Some(after.clone()), bare).unwrap();
    assert!(bare.is_random_access() && bare.is_decoding_refresh());
    assert!(bare.required_suffix_aps().eq([&suffix]));
    assert!(!bare.can_start_stream());
    assert!(!VvcSuffixHistory::default().advance(&bare));
    #[cfg(feature = "decode")]
    assert!(matches!(
        crate::decode::Decoder::default().decode(&bare),
        Err(crate::decode::DecodeError::MissingReference)
    ));
    let mut history = VvcSuffixHistory::default();
    assert!(!history.advance(&dependent));
    assert!(history.advance(&first));
    assert!(history.retained_heap_bytes() >= suffix.payload().len());
    // A different LMCS value in the same slot cannot be borrowed from a
    // new snapshot. Failure must preserve the actually delivered value.
    let mut changed = nals[..7].to_vec();
    changed.push(nal(
        VvcNaluType::SuffixApsNut,
        &[0x20, 0x42, 0x06, 0xe2, 0x80],
    ));
    let replacement = VvcAccessUnit::try_new(None, changed).unwrap();
    let changed = VvcAccessUnit::try_new(
        Some(replacement.config_after_picture().unwrap()),
        dependent.clone().into_nals(),
    )
    .unwrap();
    assert!(!history.advance(&changed));
    assert!(history.advance(&dependent));
    assert!(history.advance(&replacement));
    assert!(!history.advance(&dependent));
    assert!(history.advance(&changed));
    assert!(history.advance(&fresh));
    assert_eq!(history.retained_heap_bytes(), 0);
    assert!(!after.aps().contains(&nals[3]));
    assert_eq!(after.aps().len(), first.config().aps().len());
    let mut attempt = state.clone();
    assert!(attempt.push(nals[6].clone(), ()).is_err());
    for n in &nals[7..10] {
        state.push(n.clone(), ()).unwrap();
    }
    let second = state.finish().unwrap().unwrap();
    assert!(second.config().aps().contains(&suffix));
    assert_eq!(second.config(), &after);
    assert_eq!(second.config_after_picture().unwrap(), after);
}

#[test]
fn misplaced_application_data_and_broken_parameter_replacement_reset_old_state() {
    let nals = vtm();
    let first = VvcAccessUnit::try_new(None, nals[..7].to_vec()).unwrap();
    let mut state = VvcAccessUnitAssembler::with_config(first.config().clone());
    assert!(state.push(nal(VvcNaluType::Unspec30, &[0x80]), ()).is_err());
    assert!(matches!(
        state.push(nals[8].clone(), ()),
        Err(VvcCodecError::MissingParameterSet { .. })
    ));
    let mut state = VvcAccessUnitAssembler::with_config(first.config().clone());
    let broken = VvcNalUnit::try_new(nals[2].header(), nals[2].payload().slice(..9)).unwrap();
    state.push(broken, ()).unwrap();
    assert!(state.push(nals[5].clone(), ()).is_err());
    assert!(matches!(
        state.push(nals[5].clone(), ()),
        Err(VvcCodecError::MissingParameterSet { .. })
    ));
}
