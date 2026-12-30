//! H.266 D.7.2. VTM pictures with independently encoded D.7.1 messages.
use super::{
    buffering::{DU, Readers},
    *,
};

const TWO: &[u8] = include_bytes!("../../../../tests/vtm-subpic-id31.vvc");
const MIXED: &[u8] = include_bytes!("../../../../tests/vtm-subpic-half-left.vvc");

// One level, optional explicit fraction per subpicture, only the highest
// sublayer. For two or three subpictures ue(1) or ue(2) ends the first byte.
fn sli(level: u8, count: Option<u8>) -> Vec<u8> {
    let mut body = vec![
        203,
        4 + count.unwrap_or(0),
        count.map_or(0, |n| 8 + n),
        0,
        0,
        level,
    ];
    body.extend(std::iter::repeat_n(127, usize::from(count.unwrap_or(0))));
    body
}

fn picture(stream: &'static [u8], data: Vec<u8>) -> Vec<VvcNalUnit> {
    let mut idr = first(stream, if stream == DU { 10 } else { 6 });
    idr.insert(2, prefix(0, data));
    idr
}

// D.6.2. All three headers select every layer from layer 0. The first two
// carry ID 1 at different widths, even though the picture is a singleton.
fn scoped(ids: &[u8], omitted: bool) -> VvcNalUnit {
    let mut data = if omitted {
        [42, 1, 0x59].repeat(4096)
    } else {
        Vec::new()
    };
    data.extend([133, (ids.len() + 3) as u8]);
    data.extend_from_slice(ids);
    data.extend([42, 1, 0x58]);
    prefix(0, data)
}

#[test]
fn nesting_id_width_persists_across_aus_but_not_a_new_cvs() {
    let stream = first(DU, 17);
    let (idr, p) = stream.split_at(10);
    for omitted in [false, true] {
        let narrow = scoped(&[0x7e], omitted);
        let wide = scoped(&[0x74, 0xc0], !omitted);
        for same_au in [false, true] {
            let mut readers = Readers::default();
            let mut first = idr.to_vec();
            first.insert(2, narrow.clone());
            if same_au {
                first.insert(3, wide.clone());
                readers.picture(&first, Some(3));
            } else {
                readers.picture(&first, None);
                let mut next = p.to_vec();
                next.insert(0, wide.clone());
                readers.picture(&next, Some(0));
            }
        }
        let mut a = idr.to_vec();
        let mut b = idr.to_vec();
        a.insert(2, narrow);
        b.insert(2, wide.clone());
        let mut readers = Readers::default();
        readers.picture(&a, None);
        readers.picture(&b, None);
        let mut next = p.to_vec();
        next.insert(0, wide);
        readers.picture(&next, None);
    }
}

#[test]
fn nested_subpictures_are_limited_by_the_referenced_sps_only_in_multi_subpicture_layers() {
    // Two-bit IDs [3, 1] or [3, 1, 2]. The SPS itself is not a limit on
    // the signalled ID width. The number of targeted parts is bounded.
    for omitted in [false, true] {
        for (stream, too_many) in [(TWO, true), (DU, false)] {
            for (header, excess) in [([0x69, 0x6c], false), ([0x6d, 0x6d], true)] {
                let mut picture = first(stream, if stream == TWO { 6 } else { 10 });
                picture.insert(2, scoped(&header, omitted));
                Readers::default().picture(&picture, (too_many && excess).then_some(2));
            }
        }
        let mut suffix = if omitted {
            [42, 1, 0x59].repeat(4096)
        } else {
            Vec::new()
        };
        suffix.extend([133, 8, 0x6d, 0x6d, 132, 4, 1, 0x80, 0x12, 0x34, 0x80]);
        let mut picture = first(TWO, 6);
        picture.push(
            VvcNalUnit::try_new(
                VvcNaluHeader::new(VvcNaluType::SuffixSeiNut),
                wire_codec::ebsp::rbsp_vec_to_ebsp_bytes(suffix),
            )
            .unwrap(),
        );
        Readers::default().picture(&picture, Some(6));
    }
}

#[test]
fn nesting_requires_equal_multi_subpicture_counts_even_without_an_id_list() {
    let (map, _) = picture_timing::grouped_context();
    let one = VvcLayerId::try_from(1).unwrap();
    for (header, all) in [(0x18, false), (0x30, true), (0xb8, false), (0x97, true)] {
        for counts in [[1, 3], [2, 1], [2, 2], [2, 3]] {
            let set = [
                (VvcLayerId::BASE, counts[0], true, true),
                (one, counts[1], true, true),
            ];
            let mut au = assembler::CvsNesting::default().begin(true, 3, set, false, &map);
            let result = au.observe(&prefix(0, vec![133, 4, header, 42, 1, 0x58]));
            assert_eq!(
                result.is_err(),
                all && counts == [2, 3],
                "{header:x} {counts:?} {:?}",
                result.err()
            );
        }
    }
}

fn subpicture_stream() -> Vec<VvcNalUnit> {
    use wire_codec::{BitRead, BitWrite, MsbBitWriter, RbspBitReader};
    let mut stream = first(GROUPED, 16);
    // The replacement enhancement SPSs in subpicture_pu are 128 x 64.
    // Widen vps_ols_dpb_pic_width[0] at VPS RBSP bit 128, preserving
    // the height, format, PTLs and all following syntax.
    let mut r = RbspBitReader::new(stream[2].payload().as_ref());
    let mut w = MsbBitWriter::new();
    while w.bits_written() < 128 {
        w.write_bit(r.read_bit().unwrap());
    }
    assert_eq!(r.read_ue().unwrap(), 64);
    w.write_ue(128).unwrap();
    while r.more_rbsp_data() {
        w.write_bit(r.read_bit().unwrap());
    }
    w.write_rbsp_trailing_bits();
    stream[2] = VvcNalUnit::try_new(stream[2].header(), w.into_ebsp_bytes()).unwrap();
    stream
}

#[test]
fn enhancement_subpictures_exceed_the_original_grouped_dpb_width() {
    let mut units = first(GROUPED, 8);
    units.extend(subpicture_pu(TWO, 2, 0));
    assert_eq!(physical(units).err(), Some(11));
}

#[test]
fn sparse_nesting_checks_an_absent_multi_subpicture_layer_only_if_targeted() {
    let stream = subpicture_stream();
    for (target, reject) in [
        // Select [3,1,2] in layer 0, all layers, or OLSs 0 and 1.
        (vec![133, 6, 0x56, 0xb6, 0x80, 42, 1, 0x58], false),
        (vec![133, 5, 0x6d, 0x6d, 42, 1, 0x58], true),
        (vec![133, 6, 0xd6, 0xd6, 0xd0, 42, 1, 0x58], true),
    ] {
        let mut idr = stream[..8].to_vec();
        idr.extend(subpicture_pu(TWO, 2, 0));
        let mut next = stream[13..16].to_vec();
        next.insert(1, prefix(0, target));
        // The layer-1 subpicture PU also used PPS 0. Restore the base PPS.
        next.insert(2, stream[4].clone());
        let mut reader = VvcAccessUnitSplitter::default();
        for (group, expected) in [(idr, None), (next, reject.then_some(1))] {
            for (index, nal) in group.into_iter().enumerate() {
                assert!(reader.push(nal, index).unwrap().is_none());
            }
            let mut at = None;
            let result = reader.finish_access_unit_tracked(|&i| at = Some(i), Err);
            assert_eq!(result.is_err(), expected.is_some(), "{:?}", result.err());
            if result.is_err() {
                assert_eq!(at, expected);
            }
        }
    }
}

#[test]
fn explicit_count_and_treatment_require_only_the_sps_used_by_this_picture() {
    let mut readers = Readers::default();
    for count in [None, Some(2), Some(3)] {
        readers.picture(
            &picture(TWO, sli(48, count)),
            (count == Some(3)).then_some(2),
        );
        readers.picture(&picture(MIXED, sli(48, count)), Some(2));
    }
}

#[test]
fn inferred_vps_binds_tid_single_layer_fraction_and_general_level() {
    // FFmpeg trace_headers: sps_max_sublayers_minus1=0, general_level_idc=64.
    for (field, value) in [(2, 1), (4, 1), (5, 48)] {
        let mut readers = Readers::default();
        let mut data = sli(64, None);
        readers.picture(&picture(DU, data.clone()), None);
        data[field] = value;
        readers.picture(&picture(DU, data), Some(2));
    }
}

#[test]
fn first_au_appearance_and_content_hold_until_a_new_cvs() {
    let stream = first(DU, 17);
    let mut p = stream[10..].to_vec();
    let original = sli(64, None);
    let mut changed = original.clone();
    changed[2] |= 0x10; // sli_cbr_constraint_flag
    p.insert(0, prefix(0, original.clone()));
    let mut readers = Readers::default();
    readers.picture(&stream[..10], None);
    readers.picture(&p, Some(0));
    readers.picture(&picture(DU, original.clone()), None);
    readers.picture(&p, None);
    readers.picture(&picture(DU, changed), None);
    readers.picture(&p, Some(0));
    readers.picture(&picture(DU, original), None);
    readers.picture(&stream[..10], None);
    // Persistence does not substitute for the first-AU presence rule.
    readers.picture(&p, Some(0));
}

#[test]
fn inherited_sli_checks_the_new_picture_unless_replaced_in_the_first_au() {
    let mut readers = Readers::default();
    readers.picture(&picture(TWO, sli(48, None)), None);
    readers.picture(&first(MIXED, 6), Some(3)); // first VCL using the mixed SPS
    readers.picture(&picture(DU, sli(64, None)), None);
    readers.picture(&picture(TWO, sli(48, Some(2))), None);
}

#[test]
fn nested_and_direct_sli_bind_to_the_actual_ols_before_extraction() {
    let mut units = first(GROUPED, 13);
    // The VPS has two layers. A nonzero fraction is legal for this pair
    // of single-subpicture layers, including a wrapper targeting OLS 0.
    let mut body = sli(51, None);
    body[4] = 64;
    let mut wrapper = vec![133, 7, 0xb8];
    wrapper.extend(&body);
    units.insert(6, prefix(0, wrapper.clone()));
    units.insert(12, prefix(1, body.clone()));
    assert!(physical(units.clone()).is_ok());
    body[2] = 1;
    units[12] = prefix(1, body);
    assert_eq!(physical(units.clone()).err(), Some(12));
    wrapper[5] = 1;
    units[6] = prefix(0, wrapper);
    assert_eq!(physical(units).err(), Some(6));
}

#[test]
fn unused_sps_and_invalid_messages_do_not_supply_level_fields() {
    let mut readers = Readers::default();
    let mut data = picture(TWO, sli(48, Some(2)));
    let spare = edited(&first(MIXED, 1)[0], |bytes| bytes[0] |= 0x10); // SPS 1 unused
    data.insert(1, spare);
    readers.picture(&data, None);
    // New CVS, invalid replacement. The old two-subpicture constraints
    // cannot be applied to this picture using the unreadable replacement.
    let invalid = vec![203, 1, 0x80];
    readers.picture(&picture(MIXED, invalid.clone()), None);
    let mut conflict = invalid;
    conflict.extend(sli(48, None));
    // D.2.2 still compares the complete bytes of both declarations.
    readers.picture(&picture(TWO, conflict), Some(2));
}

#[test]
fn exact_sli_bytes_include_extensions_and_not_the_container() {
    let level = |extension| {
        let mut body = sli(64, None);
        body[1] += 1;
        body.push(extension);
        body
    };
    let mut readers = Readers::default();
    let mut p = first(DU, 17)[10..].to_vec();
    p.insert(0, prefix(0, level(0x40)));
    readers.picture(&picture(DU, level(0x40)), None);
    readers.picture(&p, None);
    // The same syntax and length, but the reserved extension bit differs.
    p[0] = prefix(0, level(0xc0));
    readers.picture(&p, Some(0));
}

fn wrapped(target: u8, data: &[u8]) -> VvcNalUnit {
    let mut body = vec![133, (1 + data.len()) as u8, target];
    body.extend(data);
    prefix(0, body)
}

#[test]
fn every_ols_has_its_own_first_au_and_cross_wrapper_content() {
    let stream = first(GROUPED, 18);
    for (target, reject) in [(0xb8, true), (0x97, false)] {
        let mut first = stream[..13].to_vec();
        let mut p = stream[13..].to_vec();
        let level = sli(51, None);
        first.insert(6, wrapped(target, &level));
        // A direct SLI addresses only OLS 1 in this two-layer CVS.
        p.insert(1, prefix(0, level));
        let mut reader = VvcAccessUnitSplitter::default();
        for (units, error) in [(first, None), (p, reject.then_some(1))] {
            for (index, nal) in units.into_iter().enumerate() {
                assert!(reader.push(nal, index).unwrap().is_none());
            }
            let mut at = None;
            let au = reader.finish_access_unit_tracked(|&i| at = Some(i), Err);
            assert_eq!(au.is_err(), error.is_some(), "{:?}", au.err());
            if error.is_some() {
                assert_eq!(at, error);
            }
        }
    }
}

#[test]
fn layered_and_independent_projection_keep_their_real_sli_and_validate_before_filtering() {
    let mut units = first(GROUPED, 13);
    units.insert(6, wrapped(0xb8, &sli(51, None)));
    let mut direct = sli(51, None);
    direct[4] = 64;
    units.insert(12, prefix(1, direct));
    let source = physical(units.clone()).unwrap();
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let plan = survey
        .select(
            &source,
            Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
            None,
        )
        .unwrap();
    let mut reader = plan.assembler().unwrap();
    for (n, t) in plan
        .extract_au(units.clone().into_iter().zip(0..).collect())
        .unwrap()
    {
        assert_ne!(*t.original(), 12);
        assert!(reader.push(n, t).unwrap().is_none());
    }
    let single = reader.finish().unwrap().unwrap();
    assert!(
        single
            .units()
            .iter()
            .any(|(_, t)| matches!(t, VvcExtractionSource::Promoted(6, origins) if origins.original_byte(2) == Some(5)))
    );
    let VvcOlsSelection::Layered(layered) = survey.select_ols(&source, None, None).unwrap() else {
        panic!()
    };
    let mut reader = layered.assembler().unwrap();
    for (n, t) in layered.extract_au(source).unwrap() {
        assert!(reader.push(n, t).unwrap().is_none());
    }
    assert!(
        reader
            .finish()
            .unwrap()
            .unwrap()
            .units()
            .iter()
            .any(|(_, t)| *t.original() == 12)
    );
    // The raw extraction entry has no SPS activation history. It does
    // know both OLS PTLs, including the OLS dropped by the selection.
    units[12] = prefix(1, sli(48, None));
    assert!(
        plan.extract_au(units.into_iter().zip(0..).collect())
            .is_err()
    );
}

#[test]
fn omitted_sli_still_uses_the_selected_temporal_bound() {
    // As in the corresponding BP test, isolate timing from the independent
    // per-PU identical-copy limit. PT lacks an in-band BP in this sample.
    let video = first(GROUPED, 4);
    let sps =
        VvcSequenceHeader::decode_wire(&mut ByteReader::from_bytes(video[3].payload().clone()))
            .unwrap();
    let vps =
        VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(video[2].payload().clone()))
            .unwrap();
    let olss = assembler::TimingOls::explicit(&vps);
    for nested in [false, true] {
        for tid in [0, 1] {
            let mut data = sli(51, None);
            data[2] = tid;
            let mut input = if nested {
                let mut body = [133, 4, 0xb8, 1, 1, 0x58].repeat(4096);
                body.extend([133, 7, 0xb8]);
                body
            } else {
                [1, 1, 0x58].repeat(4096)
            };
            input.extend(data);
            let nal = prefix(0, input);
            let VvcSyntax::Sei(sei) = nal.syntax() else {
                panic!()
            };
            assert!(sei.omitted_messages > 0);
            let mut history = assembler::CvsBuffering::default();
            let mut au = assembler::AuSei::new(3, 3, false, &olss).with_buffering(
                &mut history,
                true,
                assembler::BpLimits::sequence(&sps),
            );
            assert_eq!(au.observe(&nal).is_err(), tid != 0);
        }
    }
}

// Assemble a header-level two-layer sequence from the existing VTM pictures.
// Layer 0 continues with POC 1 while layer 1 starts another CLVS, so the
// latter's SPS can change (§7.4.3.5) without starting a source CVS.
fn subpicture_pu(raw: &'static [u8], slot: u8, poc: u8) -> Vec<VvcNalUnit> {
    first(raw, 6)
        .into_iter()
        .map(|nal| {
            let mut h = nal.header();
            h.nuh_layer_id = VvcLayerId::try_from(1).unwrap();
            let mut b = nal.payload().to_vec();
            // trace_headers: SPS/VPS IDs at bit 16, PPS's SPS ID at 22, and
            // the 8-bit POC LSB in a separate PH at 21 (including NAL header).
            match h.nal_unit_type {
                VvcNaluType::SpsNut => {
                    use wire_codec::{BitRead, BitWrite, MsbBitWriter, RbspBitReader};
                    b[0] = (slot << 4) | 1;
                    // A non-zero VPS ID adds sps_inter_layer_prediction_enabled_flag
                    // before sps_idr_rpl_present_flag. These offsets omit EPBs.
                    let (insert, stop) = if raw == TWO { (246, 901) } else { (244, 899) };
                    let mut r = RbspBitReader::new(&b);
                    let mut w = MsbBitWriter::new();
                    for bit in 16..stop {
                        if bit == insert {
                            w.write_bit(false);
                        }
                        w.write_bit(r.read_bit().unwrap());
                    }
                    assert!(r.read_bit().unwrap());
                    w.write_rbsp_trailing_bits();
                    return VvcNalUnit::try_new(h, w.into_ebsp_bytes()).unwrap();
                }
                VvcNaluType::PpsNut => b[1] |= slot << 6,
                VvcNaluType::PhNut => b[1] |= poc << 3,
                _ => {}
            }
            VvcNalUnit::try_new(h, b.into()).unwrap()
        })
        .collect()
}

#[test]
fn continuing_source_cvs_checks_the_later_layers_actual_sps_at_its_first_vcl() {
    let stream = subpicture_stream();
    for (all, later, rejected) in [
        (true, TWO, false),
        (false, MIXED, false),
        (true, MIXED, true),
    ] {
        let mut reader = VvcAccessUnitSplitter::default();
        let mut idr = stream[..8].to_vec();
        let data = sli(51, Some(2));
        idr.insert(
            6,
            if all {
                prefix(0, data)
            } else {
                wrapped(0xb8, &data)
            },
        );
        idr.extend(subpicture_pu(TWO, 2, 0));
        let mut next = vec![
            stream[13].clone(),
            stream[4].clone(),
            stream[14].clone(),
            stream[15].clone(),
        ];
        next.extend(subpicture_pu(later, 3, 1));
        for (units, start) in [(idr, true), (next, false)] {
            let mut at = None;
            for (i, nal) in units.into_iter().enumerate() {
                assert!(reader.push(nal, i).unwrap().is_none());
            }
            let au = reader.finish_access_unit_tracked(|&id| at = Some(id), Err);
            if rejected && !start {
                assert!(matches!(
                    au,
                    Err(crate::VvcCodecError::InvalidPicture {
                        reason: "SLI requires independent subpicture treatment"
                    })
                ));
                assert_eq!(at, Some(7));
            } else {
                assert_eq!(au.unwrap().unwrap().starts_cvs(), start);
            }
        }
    }
}

#[test]
fn external_parameters_and_a_retained_checkpoint_keep_their_actual_scope() {
    let idr = picture(TWO, sli(48, Some(2)));
    let mut reader = VvcAccessUnitAssembler::try_with_parameter_sets(&idr[..2]).unwrap();
    let read = |reader: &mut VvcAccessUnitAssembler<usize>, units: &[VvcNalUnit]| {
        for (i, n) in units.iter().enumerate() {
            assert!(reader.push(n.clone(), i).unwrap().is_none());
        }
        let mut at = None;
        reader
            .finish_tracked(|&i| at = Some(i), Err, |_| {})
            .map_err(|_| at)
    };
    assert_eq!(
        read(&mut reader, &idr[2..]).unwrap().unwrap().units().len(),
        idr.len() - 2
    );
    let mut saved = reader.clone();
    let mut p = first(TWO, 10)[6..].to_vec();
    p.insert(0, prefix(0, sli(48, Some(3))));
    assert_eq!(read(&mut reader, &p).unwrap_err(), Some(0));
    // Reset clears both parameter and level history after a rejected AU.
    assert!(read(&mut reader, &first(MIXED, 6)).unwrap().is_some());
    p[0] = idr[2].clone();
    assert!(read(&mut saved, &p).unwrap().is_some());
}

#[test]
fn a_reused_ols_number_in_a_different_layer_does_not_inherit_sli() {
    let mut reader = VvcAccessUnitSplitter::default();
    let prior = picture(TWO, sli(48, None))
        .into_iter()
        .map(|n| {
            let mut h = n.header();
            h.nuh_layer_id = VvcLayerId::try_from(1).unwrap();
            VvcNalUnit::try_new(h, n.payload().clone()).unwrap()
        })
        .collect();
    for units in [prior, first(MIXED, 6)] {
        for (i, n) in units.into_iter().enumerate() {
            assert!(reader.push(n, i).unwrap().is_none());
        }
        assert!(
            reader
                .finish_access_unit_tracked(|_| {}, Err)
                .unwrap()
                .unwrap()
                .starts_cvs()
        );
    }
}
