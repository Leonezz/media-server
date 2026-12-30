use super::*;
use crate::{
    VvcAccessUnitAssembler, VvcAnnexB, VvcLayerId, VvcNalUnit, VvcNaluHeader, VvcNaluType,
    access::{VvcRefPicList, VvcReference, VvcSliceType},
};
use bytes::Bytes;
use wire_codec::WireDecode;

mod ai_usage;
mod alpha;
mod display;
mod drap;
mod encoder_optimization;
mod face;
mod fields;
mod film_grain;
mod image_format;
mod layered;
mod masks;
mod modality;
mod neural;
mod omni;
mod packed;
mod packing;
mod phase;
mod regions;
mod source_timing;
mod subpictures;
mod text;
mod transforms;

#[allow(dead_code)]
#[path = "../../tests/support/refresh.rs"]
mod refresh_fixture;

const VTM: &[u8] = include_bytes!("../../../../analyzer/inputs/tests/vtm.vvc");
const VVENC_B: &[u8] = include_bytes!("../../tests/vvenc-b.vvc");

#[test]
fn vvenc_real_b_frames_preserve_their_radl_and_trailing_dependencies() {
    // VVenC 1.14.0 / FFmpeg trace_headers: IDR_W_RADL, seven RADL,
    // four STSA. Htid=5, DPB capacity=7 and reorder limit=5.
    let pocs = [7, 3, 1, 0, 2, 5, 4, 6, 11, 9, 8, 10];
    for eob in [false, true] {
        let mut units = nals(VVENC_B);
        if eob {
            units.push(nal(VvcNaluType::EobNut, &[]));
        }
        let pictures = assemble(units);
        assert_eq!(pictures.len(), pocs.len());
        let mut order = VvcOutputOrder::default();
        let mut output = Vec::new();
        for (id, au) in pictures.iter().enumerate() {
            let batch = order.observe(au, id).unwrap();
            assert_eq!(batch.poc, pocs[id]);
            assert_eq!(batch.references.len(), 1);
            if id > 0 {
                assert_eq!(au.slices()[0].slice_type(), VvcSliceType::B);
                for list in &batch.references[0].lists {
                    assert!(list[0].active);
                    for r in list.iter().filter(|entry| entry.active) {
                        let prior = r.source.id().unwrap();
                        assert!(prior < id);
                        assert_eq!(r.source.poc(), Some(pocs[prior]));
                    }
                }
            }
            output.extend(batch.before.into_iter().map(|i| pocs[i]));
            if batch.output == VvcPictureOutput::Immediate {
                output.push(batch.poc);
            }
            output.extend(batch.after.into_iter().map(|i| pocs[i]));
        }
        let count = if eob { 12 } else { 7 };
        assert_eq!(output, (0..count).collect::<Vec<_>>());
    }
}

fn nals(bytes: &[u8]) -> Vec<VvcNalUnit> {
    VvcAnnexB::decode_exact(Bytes::copy_from_slice(bytes))
        .unwrap()
        .units()
        .iter()
        .map(|n| n.nal.clone())
        .collect()
}

fn assemble(nals: impl IntoIterator<Item = VvcNalUnit>) -> Vec<VvcAccessUnit> {
    let mut assembler = VvcAccessUnitAssembler::default();
    let mut result = Vec::new();
    for n in nals {
        result.extend(assembler.push(n, ()).unwrap());
    }
    result.extend(assembler.finish().unwrap());
    result
}

fn stream_with_updates(data: &[u8], updates: &[&[u8]], eob: bool) -> Vec<VvcAccessUnit> {
    let mut units = nals(data);
    let vcl = units
        .iter()
        .enumerate()
        .filter_map(|(i, n)| n.header().nal_unit_type.is_vcl().then_some(i))
        .collect::<Vec<_>>();
    for (&at, &update) in vcl.iter().zip(updates).rev() {
        if !update.is_empty() {
            let unit = drap::prefix(0, update.to_vec());
            let mut header = unit.header();
            header.nuh_temporal_id_plus1 = units[at].header().nuh_temporal_id_plus1;
            units.insert(
                at,
                VvcNalUnit::try_new(header, unit.payload().clone()).unwrap(),
            );
        }
    }
    if eob {
        units.push(nal(VvcNaluType::EobNut, &[]));
    }
    assemble(units)
}

fn temporal_cut(input: Vec<VvcAccessUnit>, highest_tid: u8) -> Vec<VvcAccessUnit> {
    use crate::access::{VvcExtractionSource, VvcIndependentSubBitstream, VvcOperatingPoint};
    let plan = VvcIndependentSubBitstream::for_config(
        input[0].config(),
        VvcOperatingPoint::try_new(0, highest_tid).unwrap(),
        input
            .iter()
            .flat_map(|au| au.units().iter().map(|(n, _)| n.header())),
    )
    .unwrap();
    let mut reader = plan.assembler().unwrap();
    let mut kept = Vec::new();
    for au in input {
        for (unit, source) in plan
            .extract_au(au.into_nals().into_iter().zip(0..).collect())
            .unwrap()
        {
            kept.extend(reader.push(unit, source).unwrap());
        }
    }
    kept.extend(
        reader
            .push(
                nal(VvcNaluType::EobNut, &[]),
                VvcExtractionSource::Original(0),
            )
            .unwrap(),
    );
    kept.extend(reader.finish().unwrap());
    kept.into_iter()
        .map(VvcAccessUnit::without_sources)
        .collect()
}

fn nal(kind: VvcNaluType, payload: &'static [u8]) -> VvcNalUnit {
    VvcNalUnit::try_new(VvcNaluHeader::new(kind), Bytes::from_static(payload)).unwrap()
}

fn edit(n: &VvcNalUnit, change: impl FnOnce(&mut [u8])) -> VvcNalUnit {
    let mut payload = n.payload().to_vec();
    change(&mut payload);
    VvcNalUnit::try_new(n.header(), payload.into()).unwrap()
}

#[test]
fn crei_allows_the_old_active_reference_until_it_becomes_colpic() {
    // VTM 24.0 decodes all three variants with the original 3/3 DPH.
    // Keep IDR 0 in CRA 2's inactive RPL, then enable TMVP for RASL 1.
    // L0[0] = IDR 0 and L1[0] = CRA 2. Only the ColPic selection changes.
    let mut order = VvcOutputOrder::default();
    for (constrained, from_l0) in [(true, false), (true, true), (false, true)] {
        let mut stream = nals(include_bytes!("../../tests/vtm-crei.vvc"));
        stream[10] = nal(VvcNaluType::CraNut, &[0x09, 0x61, 0x3c, 0x55, 0x48, 0xa0]);
        stream[12] = edit(&stream[12], |ph| ph[1] |= 0x02);
        stream[13] = edit(&stream[13], |sh| {
            sh[0] |= 1; // strp_entry_sign_flag[0] = 1 in L0
            sh[1] |= u8::from(from_l0) << 1; // sh_collocated_from_l0_flag
            sh[2] = 0x7c; // QP, dependent quantization and byte alignment
        });
        if !constrained {
            stream.retain(|n| n.header().nal_unit_type != VvcNaluType::PrefixSeiNut);
        }
        let pictures = assemble(stream);
        order.observe(&pictures[0], 0).unwrap();
        order.observe(&pictures[1], 1).unwrap();
        let rasl = order.observe(&pictures[2], 2);
        if constrained && from_l0 {
            assert!(matches!(
                rasl,
                Err(VvcCodecError::InvalidPicture {
                    reason: "constrained RASL collocated reference precedes the associated CRA"
                })
            ));
            assert_eq!(order.retained_references().count(), 0);
            // Starting at the CRA generates an unavailable reference, with
            // no evidence of a coded picture before that CRA.
            order.observe(&pictures[1], 1).unwrap();
            let cold = order.observe(&pictures[2], 2).unwrap();
            assert!(cold.skipped_rasl);
            assert_eq!(
                cold.references[0].collocated,
                Some(VvcReferenceSource::Generated { poc: 0 })
            );
        } else {
            let refs = &rasl.unwrap().references[0];
            assert!(refs.lists[0][0].active);
            assert_eq!(refs.lists[0][0].source.id(), Some(0));
            assert_eq!(
                refs.collocated.unwrap().id(),
                Some(if from_l0 { 0 } else { 1 })
            );
        }
    }
}

#[test]
fn crei_does_not_compare_the_collocated_poc_to_the_cra_poc() {
    // VVenC's second RASL selects the first RASL: POC 23 is below
    // the CRA's 31, yet it follows that CRA in decoding order.
    let mut stream = nals(include_bytes!("../../tests/vvenc-cra.vvc"));
    let first = stream
        .iter()
        .position(|n| n.header().nal_unit_type == VvcNaluType::RaslNut)
        .unwrap();
    stream.truncate(first + 2);
    for n in &mut stream[first..] {
        *n = edit(n, |p| p[2] |= 0x20); // embedded ph_dmvr_disabled_flag
    }
    stream.insert(2, nal(VvcNaluType::PrefixSeiNut, &[207, 0, 0x80]));
    let mut order = VvcOutputOrder::default();
    let pictures = assemble(stream);
    let mut leading = Vec::new();
    for (i, picture) in pictures.iter().enumerate() {
        let batch = order.observe(picture, i).unwrap();
        if picture.coded_picture().constrained_rasl() {
            leading.push((batch.poc, batch.references[0].collocated.unwrap().poc()));
        }
    }
    assert_eq!(leading, [(23, Some(31)), (19, Some(23))]);
}

#[test]
fn vtm_low_delay_keeps_active_slots_and_immediate_output() {
    let pictures = assemble(nals(VTM));
    let mut order = VvcOutputOrder::default();
    assert_eq!(pictures.len(), 3);
    for (i, au) in pictures.iter().enumerate() {
        let result = order.observe(au, 100 + i).unwrap();
        assert_eq!(result.poc, i as i32);
        assert_eq!(result.reset, i == 0);
        assert_eq!(result.output, VvcPictureOutput::Immediate);
        assert!(result.before.is_empty() && result.after.is_empty());
        let active = result.references[0].lists[0]
            .iter()
            .filter(|r| r.active)
            .map(|r| r.source.id().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(active, (100..100 + i).rev().collect::<Vec<_>>());
        assert!(result.references[0].lists[1].iter().all(|r| !r.active));
    }
    assert_eq!(
        order.retained_references().collect::<Vec<_>>(),
        [(100, false), (101, false), (102, false)]
    );
}

// The SPS initially codes capacity 5 / reorder 0. Replacing 00101 1 by
// 011 010 gives capacity 3 / reorder 1 without shifting the following bits.
// The P and B headers below were cross-checked with FFmpeg trace_headers.
// The last three bytes are synthetic entropy data, used only for framing.
fn reordered() -> Vec<VvcNalUnit> {
    let mut units = nals(&VTM[..306]);
    units[1] = edit(&units[1], |sps| {
        assert_eq!(sps[12], 0x5f);
        sps[12] = 0xd7;
    });
    units.push(nal(
        VvcNaluType::TrailNut,
        &[0x94, 0x0a, 0x51, 0x42, 0x5b, 0xe0, 0xab, 0xcd, 0x80],
    ));
    units.push(nal(
        VvcNaluType::TrailNut,
        &[0x94, 0x06, 0x51, 0x8b, 0x53, 0xf0, 0xab, 0xcd, 0x80],
    ));
    units
}

#[test]
fn b_picture_releases_in_poc_order_and_only_eob_proves_a_final_flush() {
    for end in [None, Some(VvcNaluType::EosNut), Some(VvcNaluType::EobNut)] {
        let mut nals = reordered();
        nals.extend(end.map(|kind| nal(kind, &[])));
        let pictures = assemble(nals);
        assert_eq!(pictures[2].slices()[0].slice_type(), VvcSliceType::B);
        let mut order = VvcOutputOrder::default();
        let i = order.observe(&pictures[0], 'I').unwrap();
        let p = order.observe(&pictures[1], 'P').unwrap();
        let b = order.observe(&pictures[2], 'B').unwrap();
        assert_eq!([i.poc, p.poc, b.poc], [0, 2, 1]);
        assert_eq!(i.output, VvcPictureOutput::Implicit);
        assert!(i.before.is_empty() && i.after.is_empty());
        assert_eq!(p.output, VvcPictureOutput::Implicit);
        assert_eq!(p.before, ['I']);
        assert_eq!(b.output, VvcPictureOutput::Immediate);
        assert_eq!(b.references[0].lists[0][0].source.id(), Some('I'));
        assert_eq!(b.references[0].lists[1][0].source.id(), Some('P'));
        if end == Some(VvcNaluType::EobNut) {
            assert_eq!(b.after, ['P']);
            assert_eq!(order.retained_references().count(), 0);
        } else {
            assert!(b.after.is_empty());
        }
    }
}

#[test]
fn a_declared_complete_input_releases_the_reordered_tail_once_with_or_without_eob() {
    for end in [None, Some(VvcNaluType::EosNut), Some(VvcNaluType::EobNut)] {
        let mut nals = reordered();
        nals.extend(end.map(|kind| nal(kind, &[])));
        let pictures = assemble(nals);
        let last = &pictures[2];
        let count = last.units().len();
        let mut order = VvcOutputOrder::default();
        order.observe(&pictures[0], 'I').unwrap();
        assert_eq!(order.observe(&pictures[1], 'P').unwrap().before, ['I']);
        let batch = order.observe_final(last, 'B').unwrap();
        assert!(batch.before.is_empty());
        assert_eq!(batch.output, VvcPictureOutput::Immediate);
        assert_eq!(batch.after, ['P']);
        assert_eq!(last.units().len(), count);
        assert_eq!(
            last.units().last().unwrap().0.header().nal_unit_type,
            end.unwrap_or(VvcNaluType::TrailNut)
        );
    }
}

#[test]
fn cvss_uses_its_own_prior_output_flag_even_after_eos_and_a_parameter_change() {
    for discard in [false, true] {
        let mut stream = reordered();
        stream.push(nal(VvcNaluType::EosNut, &[]));
        let mut following = nals(&VTM[..306]);
        if discard {
            following[5] = edit(&following[5], |idr| idr[2] |= 0x08);
        }
        stream.extend(following);
        let pictures = assemble(stream);
        let mut order = VvcOutputOrder::default();
        let batches = pictures
            .iter()
            .enumerate()
            .map(|(i, p)| order.observe(p, i).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(batches.len(), 4);
        let last = &batches[3];
        assert!(last.reset);
        assert_eq!(last.poc, 0);
        assert_eq!(last.output, VvcPictureOutput::Immediate);
        if discard {
            assert_eq!(last.discarded, [1]);
            assert!(last.before.is_empty());
        } else {
            assert_eq!(last.before, [1]);
            assert!(last.discarded.is_empty());
        }
        assert_eq!(
            order.retained_references().collect::<Vec<_>>(),
            [(3, false)]
        );
    }
}

#[test]
fn missing_active_reference_does_not_publish_releases_or_revive_old_state() {
    let mut stream = reordered();
    let missing = stream.remove(6);
    stream.push(missing);
    let pictures = assemble(stream);
    let mut order = VvcOutputOrder::default();
    order.observe(&pictures[0], 0).unwrap();
    assert!(matches!(
        order.observe(&pictures[1], 1),
        Err(VvcCodecError::InvalidPicture {
            reason: "missing active reference picture"
        })
    ));
    assert_eq!(order.retained_references().count(), 0);
    assert!(order.observe(&pictures[2], 2).is_err());
    let recovered = order.observe(&pictures[0], 3).unwrap();
    assert!(recovered.reset && recovered.before.is_empty());
}

#[test]
fn a_gap_and_an_identically_configured_fresh_assembler_both_break_continuity() {
    let a = assemble(reordered());
    let b = assemble(reordered());
    let mut order = VvcOutputOrder::default();
    order.observe(&a[0], 0).unwrap();
    assert!(order.observe(&b[1], 1).is_err());
    order.observe(&b[0], 2).unwrap();
    order.reset();
    assert!(order.observe(&b[1], 3).is_err());
    order.observe(&a[0], 4).unwrap();
    let independent = order.observe(&b[0], 5).unwrap();
    assert!(independent.before.is_empty() && independent.discarded.is_empty());
    assert_eq!(order.observe(&b[1], 6).unwrap().before, [5]);
}

#[test]
fn poc_uses_signed_wrap_explicit_cycles_and_asymmetric_half_range() {
    use sequence::derive_poc;
    assert_eq!(derive_poc(1, None, 16, false, Some(15)).unwrap(), 17);
    assert_eq!(derive_poc(15, None, 16, false, Some(1)).unwrap(), -1);
    assert_eq!(derive_poc(0, None, 16, false, Some(-1)).unwrap(), 0);
    assert_eq!(derive_poc(0, None, 16, false, Some(8)).unwrap(), 16);
    assert_eq!(derive_poc(8, None, 16, false, Some(0)).unwrap(), 8);
    assert_eq!(derive_poc(3, Some(2), 16, true, None).unwrap(), 35);
    assert_eq!(derive_poc(3, None, 16, true, Some(15)).unwrap(), 3);
    assert!(derive_poc(0, None, 16, false, None).is_err());
    assert!(derive_poc(0, Some(1 << 27), 16, true, None).is_err());
    assert!(derive_poc(0, None, 16, false, Some(i32::MAX)).is_err());
}

#[test]
fn a_hidden_non_adjacent_gdr_poc_can_only_repeat_in_a_new_cvs() {
    for eos in [false, true] {
        let mut stream = nals(&refresh_fixture::intra_gdr(2));
        stream.truncate(6);
        let gdr = stream[5].clone();
        stream.push(edit(&gdr, |data| data[1] = (data[1] & 3) | 4));
        if eos {
            stream.push(nal(VvcNaluType::EosNut, &[]));
        }
        stream.push(gdr);
        let pictures = assemble(stream);
        assert_eq!(pictures.len(), 3);
        let mut order = VvcOutputOrder::default();
        for (i, au) in pictures[..2].iter().enumerate() {
            let batch = order.observe(au, i).unwrap();
            assert_eq!(batch.poc, i as i32);
            assert_eq!(batch.reset, i == 0);
            assert_eq!(batch.output, VvcPictureOutput::Hidden);
        }
        // GDR 1 has no RPL entries. The first GDR is no longer in the DPB
        // or the setOfPrevPocVals used to resolve long-term references.
        assert_eq!(
            order.retained_references().collect::<Vec<_>>(),
            [(1, false)]
        );
        let repeated = order.observe(&pictures[2], 2);
        if eos {
            let first = repeated.unwrap();
            assert_eq!(first.poc, 0);
            assert!(first.reset);
        } else {
            assert!(matches!(
                repeated,
                Err(VvcCodecError::InvalidPicture {
                    reason: "duplicate picture order count"
                })
            ));
            assert_eq!(order.retained_references().count(), 0);
        }
    }
}

#[test]
fn consecutive_au_wrap_keeps_the_same_real_reference_identity() {
    let mut stream = nals(VTM);
    for (i, low) in [(5, 255u8), (8, 0), (11, 1)] {
        stream[i] = edit(&stream[i], |slice| {
            slice[0] = (slice[0] & 0xfc) | (low >> 6);
            slice[1] = (slice[1] & 3) | (low << 2);
        });
    }
    let pictures = assemble(stream);
    let mut order = VvcOutputOrder::default();
    for (i, au) in pictures.iter().enumerate() {
        let batch = order.observe(au, i).unwrap();
        assert_eq!(batch.poc, 255 + i as i32);
        if i != 0 {
            assert_eq!(batch.references[0].lists[0][0].source.id(), Some(i - 1));
        }
    }
}

#[test]
fn weighted_deltas_do_not_advance_the_long_term_cycle_or_reuse_a_missing_msb() {
    use VvcReferenceTarget::*;
    use references::Request::{Direct, SameLayer};
    let pictures = assemble(nals(VTM));
    let mut extra = pictures[1].slices()[0].controls.lists[0].clone();
    extra.delta_poc_msb_cycle_lt = vec![Some(1), None, Some(2)];
    extra.poc_lsb_lt = vec![2, 7, 11];
    let short = |delta| VvcReference {
        ilrp_idx: None,
        st_ref_pic_flag: Some(true),
        abs_delta_poc_st: Some(delta),
        strp_entry_sign_flag: (delta != 0).then_some(true),
        rpls_poc_lsb_lt: None,
    };
    let long = || VvcReference {
        ilrp_idx: None,
        st_ref_pic_flag: Some(false),
        abs_delta_poc_st: None,
        strp_entry_sign_flag: None,
        rpls_poc_lsb_lt: None,
    };
    let inter = VvcReference {
        ilrp_idx: Some(2),
        st_ref_pic_flag: None,
        ..long()
    };
    let list = VvcRefPicList {
        ltrp_in_header_flag: Some(true),
        entries: vec![short(1), long(), inter, short(0), long(), short(3), long()],
    };
    let mut input = Sequence::next(&mut None, &Input::single(&pictures[0])).unwrap();
    input.poc = 68;
    input.modulus = 16;
    let mut result = Vec::new();
    references::targets(&list, &extra, &input, true, |target| {
        result.push(target);
        Ok(())
    })
    .unwrap();
    assert_eq!(
        result,
        [
            SameLayer(ShortTerm(66)),
            SameLayer(LongTerm(50)),
            Direct(2),
            SameLayer(ShortTerm(66)),
            SameLayer(LongTermLsb(7)),
            SameLayer(ShortTerm(63)),
            SameLayer(LongTerm(27))
        ]
    );
}

fn role(kind: VvcNaluType) -> refresh::Role {
    refresh::Role {
        kind: refresh::Kind::Uniform(kind),
        recovery: refresh::Recovery::None,
        first_field: false,
    }
}

fn picture(poc: i32) -> Picture {
    Picture {
        role: role(VvcNaluType::TrailNut),
        constrained_rasl: false,
        field: super::fields::Signal::Frame,
        layer: VvcLayerId::BASE,
        gdr_recovery_zero: false,
        tid: 0,
        non_ref: false,
        poc,
        modulus: 256,
        clvss: false,
        output: true,
        geometry: {
            static GEOMETRY: std::sync::OnceLock<crate::access::VvcReferenceGeometry> =
                std::sync::OnceLock::new();
            *GEOMETRY.get_or_init(|| assemble(nals(VTM))[0].config().reference_geometry())
        },
        subpictures: Vec::new(),
        limits: sequence::Limits {
            capacity: 3,
            reorder: 1,
            latency: None,
        },
    }
}

fn store(dpb: &mut Dpb<i32>, pic: Picture) -> VvcCodecResult<VvcOutputBatch<i32>> {
    store_timed(dpb, pic, None)
}

fn store_timed(
    dpb: &mut Dpb<i32>,
    pic: Picture,
    hrd: Option<&crate::access::OutputTime>,
) -> VvcCodecResult<VvcOutputBatch<i32>> {
    let mut batch = VvcOutputBatch::new(&pic, 1);
    dpb.store(
        &pic,
        pic.poc,
        &mut batch,
        Default::default(),
        crate::access::OutputSignals {
            hrd,
            ..Default::default()
        },
    )
    .map_err(|error| error.report(|_, _| {}))?;
    Ok(batch)
}

fn first_stamp() -> crate::access::OutputTime {
    let units = assemble(nals(include_bytes!("../../tests/vtm-pt-spacing-p.vvc")));
    crate::access::VvcHrdClock::default()
        .output_time(&units[0], 0)
        .unwrap()
        .unwrap()
}

#[test]
fn a_hidden_picture_has_no_output_clock_constraint() {
    let mut stamp = first_stamp();
    stamp.stamp.removal = 2;
    stamp.stamp.output = 1;
    let mut dpb = Dpb::default();
    let hidden = store_timed(
        &mut dpb,
        Picture {
            output: false,
            ..picture(0)
        },
        Some(&stamp),
    )
    .unwrap();
    assert_eq!(hidden.output, VvcPictureOutput::Hidden);
    assert!(matches!(
        store_timed(&mut dpb, picture(1), Some(&stamp)),
        Err(VvcCodecError::InvalidPicture {
            reason: "VVC output precedes CPB removal"
        })
    ));
}

#[test]
fn draining_an_unwitnessed_clock_cannot_mask_a_later_interval_error() {
    // A single drain releases two pairs from independent clocks. Neither
    // has seen Htid yet, but the second clock will subsequently see it.
    let mut dpb = Dpb::default();
    let mut stamp = first_stamp();
    for poc in 0..4 {
        if poc == 2 {
            stamp = first_stamp();
        }
        stamp.witnessed = false;
        stamp.stamp.output = (poc % 2) as u64;
        dpb.confirm_timing(Some(&stamp)).unwrap();
        let mut pic = picture(poc);
        pic.limits.capacity = 5;
        pic.limits.reorder = 4;
        let batch = store_timed(&mut dpb, pic, Some(&stamp)).unwrap();
        assert_eq!(batch.output, VvcPictureOutput::Implicit);
    }
    let mut batch = VvcOutputBatch::new(&picture(4), 1);
    dpb.start_sequence(false, &mut batch).unwrap();
    assert_eq!(batch.before, [0, 1, 2, 3]);
    stamp.witnessed = true;
    assert!(matches!(
        dpb.confirm_timing(Some(&stamp)),
        Err(OutputError::Signal {
            id: 3,
            signal: VvcOrderSignal::PictureTiming(0),
            reason: "VVC output interval violates FrVal"
        })
    ));
}

#[test]
fn latency_counts_only_output_pictures_reordered_past_a_pending_picture() {
    let mut dpb = Dpb::default();
    let limits = sequence::Limits::from(&crate::access::VvcDpbParameters {
        dpb_max_dec_pic_buffering_minus1: 2,
        dpb_max_num_reorder_pics: 1,
        dpb_max_latency_increase_plus1: 1,
    });
    let pending = store(
        &mut dpb,
        Picture {
            limits,
            ..picture(2)
        },
    )
    .unwrap();
    assert_eq!(pending.output, VvcPictureOutput::Implicit);
    let hidden = store(
        &mut dpb,
        Picture {
            limits,
            output: false,
            ..picture(0)
        },
    )
    .unwrap();
    assert_eq!(hidden.output, VvcPictureOutput::Hidden);
    assert!(hidden.before.is_empty() && hidden.after.is_empty());
    let shown = store(
        &mut dpb,
        Picture {
            limits,
            ..picture(1)
        },
    )
    .unwrap();
    assert_eq!(shown.output, VvcPictureOutput::Immediate);
    assert!(shown.before.is_empty());
    assert_eq!(shown.after, [2]);
}

#[test]
fn capacity_needs_an_unused_slot_even_if_all_references_have_been_displayed() {
    let mut dpb = Dpb::default();
    let pic = |poc| {
        let mut p = picture(poc);
        p.limits.capacity = 2;
        p
    };
    store(&mut dpb, pic(0)).unwrap();
    assert_eq!(store(&mut dpb, pic(1)).unwrap().before, [0]);
    assert!(store(&mut dpb.clone(), pic(2)).is_err());
    dpb.mark(
        &pic(2),
        &[references::Mark {
            poc: 0,
            long_term: false,
        }],
    );
    let batch = store(&mut dpb, pic(2)).unwrap();
    assert_eq!(batch.before, [1]);
    assert_eq!(batch.output, VvcPictureOutput::Implicit);
    assert!(dpb.retained_references().eq([(0, false), (2, false)]));
}

#[test]
fn long_term_selection_promotes_a_real_slot_and_rejects_conflicting_or_ambiguous_matches() {
    use VvcReferenceTarget::*;
    let mut dpb = Dpb::default();
    store(&mut dpb, picture(0)).unwrap();
    let target = LongTermLsb(0);
    let binding = dpb.resolve(&picture(1), 0, target, true, false).unwrap();
    let source = binding.source;
    let mut lists = VvcSliceReferences {
        lists: [vec![binding], Vec::new()],
        collocated: None,
    };
    dpb.mark(&picture(1), &lists.marking().unwrap());
    assert!(dpb.retained_references().eq([(0, true)]));
    lists.lists[1].push(VvcReferenceBinding {
        target: ShortTerm(0),
        active: false,
        ..binding
    });
    assert!(lists.marking().is_err());
    store(&mut dpb, picture(256)).unwrap();
    assert!(dpb.resolve(&picture(257), 0, target, true, false).is_err());
    assert_eq!(
        dpb.resolve(&picture(257), 0, LongTerm(0), true, false)
            .unwrap()
            .source,
        source
    );
    assert_eq!(
        dpb.resolve(&picture(257), 0, LongTerm(256), true, false)
            .unwrap()
            .source
            .id(),
        Some(256)
    );
}

#[test]
fn generated_references_have_no_source_or_output_and_are_confined_to_recovery() {
    use VvcReferenceSource::*;
    use VvcReferenceTarget::*;
    let mut dpb = Dpb::<i32>::default();
    let mut recovery = picture(4);
    recovery.role = role(VvcNaluType::GdrNut);
    recovery.clvss = true;
    recovery.output = false;
    recovery.role.recovery = refresh::Recovery::Recovering;
    assert_eq!(
        dpb.resolve(&recovery, 0, ShortTerm(3), true, false)
            .unwrap()
            .source,
        Generated { poc: 3 }
    );
    assert_eq!(
        dpb.resolve(&recovery, 0, LongTermLsb(1), false, false)
            .unwrap()
            .source,
        Generated { poc: 1 }
    );
    assert!(
        dpb.resolve(&recovery, 0, ShortTerm(2), true, false)
            .is_err()
    );
    assert_eq!(dpb.retained_references().count(), 0);
    assert!(
        dpb.resolve(&picture(5), 0, ShortTerm(3), true, false)
            .is_err()
    );
    assert_eq!(
        dpb.resolve(&picture(5), 0, ShortTerm(2), false, false)
            .unwrap()
            .source,
        Missing
    );
    let mut batch = store(&mut dpb, recovery).unwrap();
    dpb.end_bitstream(VvcLayerId::BASE, &mut batch).unwrap();
    assert_eq!(batch.output, VvcPictureOutput::Hidden);
    assert!(batch.before.is_empty() && batch.after.is_empty());
}

#[test]
fn temporal_switching_rejects_active_dependencies_on_earlier_pictures_of_its_sublayer() {
    let mut dpb = Dpb::default();
    let mut prior = picture(0);
    prior.tid = 1;
    store(&mut dpb, prior).unwrap();
    let target = VvcReferenceTarget::ShortTerm(0);
    assert!(dpb.resolve(&picture(1), 0, target, true, false).is_err());
    let switch = Picture {
        role: role(VvcNaluType::StsaNut),
        tid: 1,
        ..picture(1)
    };
    assert!(dpb.resolve(&switch, 0, target, true, false).is_err());
    assert_eq!(
        dpb.resolve(&switch, 0, target, false, false)
            .unwrap()
            .source
            .id(),
        Some(0)
    );
    dpb.mark(
        &switch,
        &[references::Mark {
            poc: 0,
            long_term: false,
        }],
    );
    let later = Picture {
        tid: 1,
        ..picture(2)
    };
    assert!(dpb.resolve(&later, 0, target, true, false).is_err());
    let enhancement = Picture {
        tid: 2,
        ..picture(3)
    };
    assert_eq!(
        dpb.resolve(&enhancement, 0, target, true, false)
            .unwrap()
            .source
            .id(),
        Some(0)
    );
}

#[test]
fn non_reference_picture_can_be_displayed_but_not_selected_by_a_later_slice() {
    let mut stream = nals(VTM);
    stream[8] = edit(&stream[8], |data| data[0] |= 0x20);
    let frames = assemble(stream);
    assert!(frames[1].picture_header().prefix.ph_non_ref_pic_flag);
    let mut order = VvcOutputOrder::default();
    order.observe(&frames[0], 0).unwrap();
    let p = order.observe(&frames[1], 1).unwrap();
    assert_eq!(p.output, VvcPictureOutput::Immediate);
    assert!(order.retained_references().eq([(0, false)]));
    assert!(order.observe(&frames[2], 2).is_err());
    assert_eq!(order.retained_references().count(), 0);
}

#[test]
fn missing_pps_can_be_declared_between_pictures_without_restarting_the_dpb() {
    let mut raw = VTM.to_vec();
    raw[376..382].copy_from_slice(&[0x92, 0x01, 0x94, 0x52, 0x81, 0xbc]);
    let units = nals(&raw);
    let pps = edit(&units[2], |data| data[0] = 4); // PPS 1
    let mut parser = VvcAccessUnitAssembler::default();
    for nal in &units[..7] {
        assert!(parser.push(nal.clone(), ()).unwrap().is_none());
    }
    let first = parser.finish().unwrap().unwrap();
    let mut order = VvcOutputOrder::default();
    order.observe(&first, 0).unwrap();
    parser.supply_missing_parameters([&pps]).unwrap();
    for nal in &units[7..10] {
        assert!(parser.push(nal.clone(), ()).unwrap().is_none());
    }
    let second = parser.finish().unwrap().unwrap();
    assert!(second.follows(&first.position()));
    assert_eq!(second.config().pps(), &pps);
    assert_eq!(second.units().len(), 3); // No synthetic parameter NAL.
    let batch = order.observe(&second, 1).unwrap();
    assert!(!batch.reset);
    assert_eq!(batch.references[0].lists[0][0].source.id(), Some(0));

    // No partial update or former reference state can survive an error.
    let suffix = VvcNalUnit::try_new(
        VvcNaluHeader::new(VvcNaluType::SuffixApsNut),
        units[3].payload().clone(),
    )
    .unwrap();
    let new = edit(&units[2], |data| data[0] = 8);
    for bad in [&pps, &units[2], &suffix, &units[8], &new] {
        let mut fork = parser.clone();
        assert!(fork.supply_missing_parameters([&new, bad]).is_err());
        assert!(fork.push(units[8].clone(), ()).is_err());
    }
    parser.push(units[10].clone(), ()).unwrap(); // Pending AUD.
    assert!(parser.supply_missing_parameters([&new]).is_err());
    assert!(parser.finish().unwrap().is_none());
}

#[test]
fn an_external_temporal_limit_selects_the_matching_sps_dpb_table() {
    use crate::access::VvcOperatingPoint;
    use wire_codec::{BitRead, BitWrite, MsbBitWriter, RbspBitReader};

    // Keep only VVenC's TemporalId 0 IDR. In the original SPS, FFmpeg's
    // trace_headers places sps_sublayer_dpb_params_flag at NAL bit 118.
    // Add five low-delay tables before the original highest-sublayer table.
    let mut units = nals(VVENC_B);
    units.truncate(3);
    let sps = &units[0];
    let mut reader = RbspBitReader::new(sps.payload().as_ref());
    let mut writer = MsbBitWriter::new();
    while writer.bits_written() < 118 - 16 {
        writer.write_bit(reader.read_bit().unwrap());
    }
    assert!(!reader.read_bit().unwrap());
    writer.write_bit(true);
    for _ in 0..5 {
        writer.write_ue(6).unwrap(); // capacity 7
        writer.write_ue(0).unwrap(); // no reordering
        writer.write_ue(0).unwrap(); // no latency constraint
    }
    while reader.more_rbsp_data() {
        writer.write_bit(reader.read_bit().unwrap());
    }
    writer.write_rbsp_trailing_bits();
    units[0] = VvcNalUnit::try_new(sps.header(), writer.into_ebsp_bytes()).unwrap();

    for (htid, expected) in [
        (0, VvcPictureOutput::Immediate),
        (5, VvcPictureOutput::Implicit),
    ] {
        let point = VvcOperatingPoint::try_new(0, htid).unwrap();
        let mut parser = VvcAccessUnitAssembler::default().with_operating_point(point);
        for nal in &units {
            assert!(parser.push(nal.clone(), ()).unwrap().is_none());
        }
        let au = parser.finish().unwrap().unwrap();
        assert_eq!(au.operating_point(), point);
        let batch = VvcOutputOrder::default().observe(&au, 0).unwrap();
        assert_eq!(batch.output, expected);
    }
}

#[test]
fn inherited_irap_only_and_replaced_temporal_limits_use_the_assembled_operating_point() {
    let idr = nals(&VTM[..364]);
    let mut stream = idr.clone();
    stream.insert(1, nal(VvcNaluType::OpiNut, &[0x42])); // opi_htid_plus1 = 0
    stream.extend(idr); // Same choice without a repeated OPI.
    let mut low_delay = nals(VTM);
    low_delay.insert(1, nal(VvcNaluType::OpiNut, &[0x4a])); // opi_htid_plus1 = 1
    stream.extend(low_delay);
    let frames = assemble(stream);
    assert_eq!(frames.len(), 5);
    let mut order = VvcOutputOrder::default();
    for (i, au) in frames.iter().enumerate() {
        assert_eq!(au.operating_point().htid_plus1(), u8::from(i >= 2));
        assert_eq!(au.operating_point().highest_tid(), 0);
        let batch = order.observe(au, i).unwrap();
        assert_eq!(batch.poc, [0, 0, 0, 1, 2][i]);
        assert_eq!(batch.reset, i <= 2);
        assert_eq!(batch.output, VvcPictureOutput::Immediate);
    }
}

fn cropped_geometry() -> crate::access::VvcReferenceGeometry {
    // Same VTM SPS with in-sequence resolution changes enabled. The PPS
    // codes 64x64 samples and a 62x62 conformance/scaling window.
    let sps = edit(&nals(VTM)[1], |payload| payload[6] |= 0x20);
    let pps = nal(
        VvcNaluType::PpsNut,
        &[0, 0, 0x41, 0x02, 0x0e, 0xa8, 0x98, 0x40, 0x80],
    );
    crate::VvcConfig::try_new(None, sps, pps)
        .unwrap()
        .reference_geometry()
}

#[test]
fn a_reference_uses_its_own_geometry_and_tmvp_cannot_select_a_resampled_picture() {
    let mut dpb = Dpb::default();
    let mut prior = picture(0);
    prior.geometry = cropped_geometry();
    store(&mut dpb, prior).unwrap();
    let current = picture(1);
    let target = VvcReferenceTarget::ShortTerm(0);
    let slot = dpb.resolve(&current, 0, target, true, false).unwrap();
    let scale = slot.scale.unwrap();
    assert!(scale.constraints_active);
    assert_eq!([scale.x, scale.y], [7936, 10581]); // (62 / 128, 62 / 96), Q14
    assert!(dpb.resolve(&current, 0, target, true, true).is_err());
    let missing = dpb
        .resolve(&current, 0, VvcReferenceTarget::ShortTerm(-1), false, false)
        .unwrap();
    assert!(missing.scale.is_none());
}

#[test]
fn pps_replacement_preserves_the_old_scaling_window_and_validates_the_selected_colpic() {
    use VvcNaluType::PpsNut;
    // FFmpeg trace_headers verified the four offsets (+1 in chroma units)
    // and ph_temporal_mvp_enabled_flag at NAL bit 35. The modified P slices
    // are used for reference derivation, not entropy decoding.
    let scaled = nal(
        PpsNut,
        &[
            0, 0, 0x20, 0x40, 0xc2, 0xa4, 0x92, 0x90, 0x80, 0x08, 0x1e, 0xc8, 0x59, 0x65, 0x88,
        ],
    );
    for tmvp in [false, true] {
        let mut stream = nals(VTM);
        if !tmvp {
            stream[8] = edit(&stream[8], |p| p[2] &= !0x10);
        }
        let original = std::mem::replace(&mut stream[2], scaled.clone());
        stream.insert(8, original);
        let pictures = assemble(stream);
        let mut order = VvcOutputOrder::default();
        order.observe(&pictures[0], 0).unwrap();
        let p = order.observe(&pictures[1], 1);
        if tmvp {
            assert!(matches!(
                p,
                Err(VvcCodecError::InvalidPicture {
                    reason: "incompatible collocated reference geometry"
                })
            ));
            assert_eq!(order.retained_references().count(), 0);
            assert!(order.observe(&pictures[2], 2).is_err());
        } else {
            let first = p.unwrap();
            assert!(first.references[0].collocated.is_none());
            let scale = first.references[0].lists[0][0].scale.unwrap();
            assert_eq!([scale.x, scale.y], [15_872, 15_701]);
            assert!(scale.constraints_active);
            let last = order.observe(&pictures[2], 2).unwrap();
            let refs = &last.references[0];
            assert_eq!(refs.collocated.unwrap().id(), Some(1));
            assert!(!refs.lists[0][0].scale.unwrap().constraints_active);
            assert_eq!(refs.lists[0][1].scale, Some(scale));
        }
    }
}
