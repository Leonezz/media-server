//! H.266 D.12.14 and H.274 §8.31.2. Payloads from VTM 24.0
//! --SEIEOIEnabled with all six optimizations, two axes or cancellation.
use super::{drap::prefix, stream_with_updates as stream, *};
use crate::access::VvcAccessUnitSplitter;
use VvcDisplayState::{Cancelled, Signalled, Unknown};
use wire_codec::{BitWrite, MsbBitWriter};

const KEEP: &[u8] = &[
    215, 14, 0x78, 0, 63, 0, 27, 0x11, 0x93, 0, 255, 0, 191, 0, 13, 7,
];
const ONCE: &[u8] = &[215, 7, 44, 0, 5, 0, 2, 48, 176];
const CANCEL: &[u8] = &[215, 1, 0xc0];
const TIMING: &[u8] = include_bytes!("../../../tests/vtm-shutter-timing.vvc");
const RPR: &[u8] = include_bytes!("../../../tests/vtm-rpr-p.vvc");
const SLICES: &[u8] = include_bytes!("../../../tests/vtm-slice-qp.vvc");

fn events(aus: &[VvcAccessUnit]) -> Vec<VvcEncoderOptimizationOutput<usize>> {
    let mut order = VvcOutputOrder::default();
    let mut out = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        out.extend(order.observe(au, i).unwrap().encoder_optimization);
    }
    for e in &out {
        let s = e.source;
        assert_eq!(
            aus[s.id].encoder_optimization_update(),
            Some((s.nal, s.rbsp_offset))
        );
    }
    out
}

#[test]
fn output_recomputes_pic_quant_but_does_not_inherit_a_source_picture_flag() {
    let out = events(&stream(TIMING, &[KEEP], true));
    assert!(
        out.iter()
            .map(|e| (e.id, e.pic_quant, e.source_picture_indicated))
            .eq([(0, 29, true), (2, 41, false), (1, 40, false)])
    );
    for e in &out {
        assert_eq!(e.source.id, 0);
        let Signalled(info) = e.state else { panic!() };
        assert_eq!(info.eoi_src_pic_flag, Some(true));
    }
    // Reused caller identities cannot turn an inherited flag into evidence.
    let mut order = VvcOutputOrder::default();
    let reused = stream(TIMING, &[KEEP], true)
        .iter()
        .flat_map(|au| order.observe(au, ()).unwrap().encoder_optimization)
        .collect::<Vec<_>>();
    assert!(
        reused
            .iter()
            .map(|e| e.source_picture_indicated)
            .eq([true, false, false])
    );
    let out = events(&stream(TIMING, &[&[], &[], KEEP], true));
    assert!(out.iter().map(|e| (e.id, e.source.id)).eq([(2, 2), (1, 2)]));
}

#[test]
fn cancellation_and_one_picture_updates_end_previous_history_while_reserved_masks_do_not() {
    for m in [ONCE, CANCEL] {
        let out = events(&stream(TIMING, &[KEEP, &[], m], true));
        assert!(out.iter().map(|e| (e.id, e.source.id)).eq([(0, 0), (2, 2)]));
        assert_eq!(out[1].state == Cancelled, m == CANCEL);
    }
    // A cancellation in a suffix applies just like one in a prefix.
    let mut units = stream(TIMING, &[KEEP], false)
        .into_iter()
        .flat_map(VvcAccessUnit::into_nals)
        .collect::<Vec<_>>();
    let mut header = units.last().unwrap().header();
    header.nal_unit_type = VvcNaluType::SuffixSeiNut;
    units.push(VvcNalUnit::try_new(header, Bytes::from_static(&[215, 1, 0xc0, 0x80])).unwrap());
    units.push(nal(VvcNaluType::EobNut, &[]));
    let out = events(&assemble(units));
    assert_eq!((out.len(), out[1].id, out[1].state), (2, 2, Cancelled));
    let ignored = stream(TIMING, &[KEEP, &[], &[215, 3, 0, 0, 64]], true);
    assert_eq!(ignored[2].encoder_optimization_update(), None);
    assert!(events(&ignored).iter().map(|e| e.source.id).eq([0, 0, 0]));
}

fn quant(delta: u64, outside: bool) -> Vec<u8> {
    let mut b = MsbBitWriter::new();
    b.write_bytes(&[64, 0, 1, 0, 2]).unwrap();
    b.write_ue(delta).unwrap();
    if delta != 0 {
        b.write_bit(outside);
    }
    if !b.is_byte_aligned() {
        b.write_rbsp_trailing_bits();
    }
    let body = b.into_vec();
    [&[215, body.len() as u8][..], &body].concat()
}

fn size(width: u32, height: u32) -> Vec<u8> {
    let mut b = MsbBitWriter::new();
    b.write_bytes(&[64, 0, 4]).unwrap();
    b.write_bit(true);
    b.write_bits(16, u64::from(width - 1)).unwrap();
    b.write_bits(16, u64::from(height - 1)).unwrap();
    b.write_rbsp_trailing_bits();
    [&[215, 8][..], &b.into_vec()].concat()
}

fn single(update: &[u8]) -> (Vec<VvcNalUnit>, usize) {
    let mut units = assemble(nals(SLICES)).remove(0).into_nals();
    let i = units
        .iter()
        .position(|n| n.header().nal_unit_type.is_vcl())
        .unwrap();
    units.insert(i, prefix(0, update.to_vec()));
    (units, i)
}

#[test]
fn first_slice_quant_limits_are_inclusive_and_fail_at_the_declaring_nal() {
    let aus = stream(SLICES, &[&quant(0, false)], true);
    assert_eq!(aus[0].slices().len(), 2);
    assert!(
        aus[0]
            .slices()
            .iter()
            .map(|s| s.controls.sh_qp_delta)
            .eq([Some(-6), Some(-4)])
    );
    assert!(events(&aus).iter().map(|e| e.pic_quant).eq([28, 36, 35]));
    // 10-bit, initial QP 34. Slice 0 gives 28 and slice 1 gives 30.
    for (delta, outside) in [(35, true), (40, false)] {
        VvcAccessUnit::try_new(None, single(&quant(delta, outside)).0).unwrap();
        let mut reader = VvcAccessUnitAssembler::default();
        let (units, expected) = single(&quant(delta + 1, outside));
        for (i, n) in units.into_iter().enumerate() {
            assert!(reader.push(n, i).unwrap().is_none());
        }
        let mut at = None;
        assert!(
            reader
                .finish_tracked(|&i| at = Some(i), Err, |_| {})
                .is_err()
        );
        assert_eq!(at, Some(expected));
        for n in single(KEEP).0 {
            reader.push(n, 5).unwrap();
        }
        assert!(reader.finish().unwrap().is_some());
    }
}

#[test]
fn original_dimensions_use_the_physical_cropped_grid_before_projection() {
    for (w, h, valid) in [(128, 128, false), (128, 127, true), (129, 128, true)] {
        let (units, expected) = single(&size(w, h));
        assert_eq!(VvcAccessUnit::try_new(None, units.clone()).is_ok(), valid);
        let mut reader = VvcAccessUnitSplitter::default();
        for (i, n) in units.into_iter().enumerate() {
            assert!(reader.push(n, i).unwrap().is_none());
        }
        let mut at = None;
        assert_eq!(
            reader
                .finish_tracked(|&i| at = Some(i), Err, |_| {})
                .is_ok(),
            valid
        );
        if !valid {
            assert_eq!(at, Some(expected));
        }
    }
}

#[test]
fn inherited_quant_and_resampling_fail_at_the_earlier_au_and_allow_restart() {
    // 29 + 23 and 40 + 23 fit. The later decoded POC 1 has PicQuant 41.
    for (data, update) in [(TIMING, quant(23, true)), (RPR, size(96, 64))] {
        let input = stream(data, &[&update], true);
        let mut order = VvcOutputOrder::default();
        let mut at = None;
        let bad = input.iter().enumerate().find_map(|(i, au)| {
            order
                .observe_tracked(au, i, |id, signal| at = Some((id, signal)))
                .err()
        });
        assert!(bad.is_some());
        let (n, _) = input[0].encoder_optimization_update().unwrap();
        assert_eq!(at, Some((0, VvcOrderSignal::EncoderOptimization(n))));
        let valid = stream(data, &[&update, CANCEL, CANCEL], true);
        for (i, au) in valid.iter().enumerate() {
            order.observe(au, i).unwrap();
        }
    }
}

#[test]
fn nested_optimization_identifies_a_source_picture_only_in_its_own_pu() {
    for repeat in [false, true] {
        let mut units = nals(include_bytes!("../../../tests/vtm-ilrp.vvc"));
        units.insert(6, prefix(0, [&[133, 17, 0x30][..], KEEP].concat()));
        let second = units
            .iter()
            .position(|n| n.header().nal_unit_type.is_vcl() && n.header().nuh_layer_id.get() == 1)
            .unwrap();
        if repeat {
            units.insert(second, prefix(1, KEEP.to_vec()));
        }
        units.push(nal(VvcNaluType::EobNut, &[]));
        let mut splitter = VvcAccessUnitSplitter::default();
        let first = units
            .iter()
            .enumerate()
            .find_map(|(i, n)| splitter.push(n.clone(), i).unwrap())
            .unwrap();
        let aus = layered::projected(units);
        let mut order = VvcLayeredOutputOrder::default();
        let mut out = Vec::new();
        for (i, au) in aus.iter().enumerate() {
            for pu in au.pictures() {
                let layer = pu.layer_id();
                assert_eq!(
                    pu.encoder_optimization_update(),
                    au.encoder_optimization_update(layer)
                );
                if i == 0 {
                    let expected = if repeat && layer.get() == 1 {
                        (second, 2)
                    } else {
                        (6, 5)
                    };
                    assert_eq!(first.encoder_optimization_update(layer), Some(expected));
                }
            }
            for pu in order.observe_au(au, &[i * 2, i * 2 + 1]).unwrap() {
                out.extend(pu.batch.encoder_optimization);
            }
        }
        assert!(
            out.iter()
                .map(|e| (e.id, e.source.id, e.source_picture_indicated))
                .eq([(1, 1, repeat), (3, 1, false), (5, 1, false)])
        );
        let s = out[0].source;
        assert_eq!(
            aus[0]
                .pictures()
                .nth(1)
                .unwrap()
                .encoder_optimization_update(),
            Some((s.nal, s.rbsp_offset))
        );
    }
}

#[test]
fn local_subpicture_coverage_does_not_persist_without_evidence() {
    for persistent in [false, true] {
        let mut units = nals(include_bytes!("../../../tests/vtm-subpic-id31.vvc"));
        let mut raw = [42, 1, 0x59].repeat(4096);
        raw.extend([133, 5, 0x5a, 0xe0]);
        raw.extend(CANCEL);
        if persistent {
            raw.extend([133, 18, 0x5a, 0x60]);
            raw.extend(KEEP);
        }
        units.insert(2, prefix(0, raw));
        units.push(nal(VvcNaluType::EobNut, &[]));
        let out = events(&assemble(units));
        assert_eq!(out.len(), if persistent { 2 } else { 1 });
        assert!(out.iter().all(|e| e.state == Unknown
            && !e.source_picture_indicated
            && e.source.rbsp_offset == 4096 * 3 + if persistent { 13 } else { 6 }));
    }
}

#[test]
fn hidden_cancellation_and_retired_clvs_do_not_control_the_next_output() {
    let aus = stream(TIMING, &[KEEP, CANCEL], false);
    let mut dpb = Dpb::default();
    let mut released = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        let mut pic = picture(i as i32);
        pic.output = i != 1;
        pic.limits.reorder = 0;
        let mut batch = VvcOutputBatch::new(&pic, 1);
        dpb.store(&pic, i, &mut batch, Default::default(), au.output_signals())
            .unwrap();
        released.extend(batch.encoder_optimization);
    }
    assert!(
        released
            .iter()
            .map(|e| (e.id, e.source.id))
            .eq([(0, 0), (2, 0)])
    );
    for discard in [false, true] {
        let mut units = reordered();
        units.insert(5, prefix(0, KEEP.to_vec()));
        units.push(nal(VvcNaluType::EosNut, &[]));
        let mut next = nals(&VTM[..306]);
        if discard {
            next[5] = edit(&next[5], |idr| idr[2] |= 8);
        }
        units.extend(next);
        units.push(nal(VvcNaluType::EobNut, &[]));
        let out = events(&assemble(units));
        // POCs 0 and 1 have already bumped. Only POC 2 is pending.
        let expected: &[usize] = if discard { &[0, 2] } else { &[0, 2, 1] };
        assert!(out.iter().map(|e| e.id).eq(expected.iter().copied()));
        assert!(out.iter().all(|e| e.source.id == 0));
    }
}

#[test]
fn matching_content_is_required_across_direct_and_nested_signals() {
    for (other, valid) in [(KEEP, true), (CANCEL, false)] {
        let payload = [KEEP, &[133, 1 + other.len() as u8, 0x30], other].concat();
        let (units, i) = single(&payload);
        let result = VvcAccessUnit::try_new(None, units);
        assert_eq!(result.is_ok(), valid);
        if let Ok(au) = result {
            assert_eq!(au.encoder_optimization_update(), Some((i, 2)));
        }
    }
}

#[test]
fn hidden_dependency_still_checks_local_quant_at_its_own_sei() {
    use crate::access::{VvcLayerSurvey, VvcOlsSelection};
    // VTM ILRP OLS 1 decodes the base PU without outputting it.
    let mut units = nals(include_bytes!("../../../tests/vtm-ilrp.vvc"));
    units.insert(6, prefix(0, quant(1023, true)));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let mut splitter = VvcAccessUnitSplitter::default();
    let first = units
        .into_iter()
        .enumerate()
        .find_map(|(i, n)| splitter.push(n, i).unwrap())
        .unwrap();
    assert_eq!(
        first.encoder_optimization_update(VvcLayerId::BASE),
        Some((6, 2))
    );
    let VvcOlsSelection::Layered(plan) = survey.select_ols(&first, None, None).unwrap() else {
        panic!()
    };
    assert!(!plan.is_output_layer(VvcLayerId::BASE));
    let mut reader = plan.assembler().unwrap();
    for (n, source) in plan.extract_au(first).unwrap() {
        assert!(reader.push(n, source).unwrap().is_none());
    }
    let mut at = None;
    let err = reader
        .finish_tracked(|source| at = Some(*source.original()))
        .unwrap_err();
    assert!(matches!(
        err,
        VvcCodecError::InvalidPicture {
            reason: "EOI quantization threshold outside picture QP range"
        }
    ));
    assert_eq!(at, Some(6));
}
