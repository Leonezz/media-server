//! H.274 §8.16.2. Keep the VTM pictures, change the SPS field sequence
//! and frame-only constraint, and insert complete prefix SEI NAL units.
use super::*;
use crate::output::fields::Signal;

fn original_nal(signal: VvcOrderSignal) -> usize {
    let VvcOrderSignal::FieldPair(nal) = signal else {
        panic!("{signal:?}")
    };
    nal
}

pub(super) const TOP_FIRST: u8 = 0xb9;
const BOTTOM_FIRST: u8 = 0xf9;
const TOP_SECOND: u8 = 0xa9;
const BOTTOM_SECOND: u8 = 0xe9;
const UNPAIRED: u8 = 0x92;

fn field(layer: u8, value: u8) -> VvcNalUnit {
    let mut h = VvcNaluHeader::new(VvcNaluType::PrefixSeiNut);
    h.nuh_layer_id = VvcLayerId::try_from(layer).unwrap();
    VvcNalUnit::try_new(h, vec![168, 1, value, 0x80].into()).unwrap()
}

fn coded_fields(mut units: Vec<VvcNalUnit>, signals: &[u8]) -> Vec<VvcNalUnit> {
    units[1] = edit(&units[1], |sps| {
        sps[4] &= !0x80; // ptl_frame_only_constraint_flag
        sps[110] |= 0x80; // sps_field_seq_flag, NAL bit 896
    });
    let mut signals = signals.iter();
    let mut out = Vec::new();
    for unit in units {
        if unit.header().nal_unit_type.is_vcl() {
            out.push(field(0, *signals.next().unwrap()));
        }
        out.push(unit);
    }
    assert!(signals.next().is_none());
    out
}

pub(super) fn fields(signals: &[u8], eob: bool) -> Vec<VvcAccessUnit> {
    let mut units = coded_fields(nals(VTM)[..[0, 7, 10, 13][signals.len()]].to_vec(), signals);
    if eob {
        units.push(nal(VvcNaluType::EobNut, &[]));
    }
    assemble(units)
}

#[test]
fn field_pair_alternates_only_when_signalled_and_is_complete_at_eob() {
    for (signals, eob, expected) in [
        (vec![TOP_FIRST, BOTTOM_SECOND], true, true),
        (vec![BOTTOM_FIRST, TOP_SECOND], true, true),
        (vec![UNPAIRED, UNPAIRED], true, true),
        (vec![TOP_FIRST], false, true),
        (vec![TOP_FIRST], true, false),
        (vec![TOP_SECOND], true, false),
        (vec![TOP_FIRST, TOP_SECOND], true, false),
        (vec![BOTTOM_FIRST, BOTTOM_FIRST], true, false),
        (vec![UNPAIRED, BOTTOM_SECOND], true, false),
        (vec![TOP_FIRST, UNPAIRED, BOTTOM_SECOND], true, false),
    ] {
        let mut order = VvcOutputOrder::default();
        let pictures = fields(&signals, eob);
        assert_eq!(pictures.len(), signals.len());
        let ok = pictures
            .iter()
            .enumerate()
            .all(|(id, au)| order.observe(au, id).is_ok());
        assert_eq!(ok, expected, "{signals:x?}, EOB={eob}");
    }
}

#[test]
fn field_pair_reports_the_original_picture_and_recovers_after_failure() {
    for (signals, source) in [
        (vec![TOP_FIRST, TOP_SECOND], (1, 1)),
        (vec![UNPAIRED, TOP_SECOND], (1, 1)),
        (vec![TOP_FIRST, UNPAIRED], (0, 5)),
        (vec![BOTTOM_FIRST, TOP_FIRST], (0, 5)),
        (vec![UNPAIRED, BOTTOM_FIRST], (1, 1)),
        (vec![TOP_SECOND], (0, 5)),
    ] {
        let mut order = VvcOutputOrder::default();
        let mut at = None;
        let pictures = fields(&signals, true);
        let (last, prior) = pictures.split_last().unwrap();
        for (id, au) in prior.iter().enumerate() {
            order.observe_tracked(au, id, |_, _| panic!()).unwrap();
        }
        let result = order.observe_tracked(last, prior.len(), |id, signal| {
            at = Some((id, original_nal(signal)));
        });
        assert!(matches!(result, Err(VvcCodecError::InvalidPicture { .. })));
        assert_eq!(at, Some(source));
        let (id, index) = source;
        assert_eq!(pictures[id].units()[index].0, field(0, signals[id]));
        assert_eq!(order.retained_references().count(), 0);
        let good = fields(&[TOP_FIRST, BOTTOM_SECOND], true);
        // A reference error has no FFI source.
        assert!(order.observe_tracked(&good[1], 9, |_, _| panic!()).is_err());
        assert!(order.observe(&good[0], 10).unwrap().reset);
        order.observe(&good[1], 11).unwrap();
    }
}

#[test]
fn field_pair_follows_poc_and_not_coded_order() {
    for second in [BOTTOM_SECOND, TOP_SECOND] {
        // Coded order 0, 2, 1. The unpaired picture follows the pair.
        let mut units = coded_fields(reordered(), &[TOP_FIRST, UNPAIRED, second]);
        units.push(nal(VvcNaluType::EobNut, &[]));
        let aus = assemble(units);
        let mut order = VvcOutputOrder::default();
        assert_eq!(order.observe(&aus[0], 0).unwrap().poc, 0);
        assert_eq!(order.observe(&aus[1], 1).unwrap().before, [0]);
        let mut at = None;
        let result = order.observe_tracked(&aus[2], 2, |id, signal| {
            at = Some((id, original_nal(signal)));
        });
        if second == TOP_SECOND {
            assert!(result.is_err());
            assert_eq!(at, Some((2, 0)));
        } else {
            assert_eq!(result.unwrap().after, [1]);
            assert_eq!(at, None);
        }
    }
}

#[test]
fn field_pair_eos_defers_the_decision_to_the_new_cvss() {
    for discard in [false, true] {
        let mut units = coded_fields(reordered(), &[TOP_FIRST, TOP_FIRST, BOTTOM_SECOND]);
        units.push(nal(VvcNaluType::EosNut, &[]));
        let mut following = nals(&VTM[..306]);
        if discard {
            following[5] = edit(&following[5], |idr| idr[2] |= 0x08);
        }
        units.extend(following);
        let aus = assemble(units);
        let mut order = VvcOutputOrder::default();
        for (id, au) in aus[..3].iter().enumerate() {
            order.observe(au, id).unwrap();
        }
        let mut at = None;
        let result = order.observe_tracked(&aus[3], 3, |id, signal| {
            at = Some((id, original_nal(signal)));
        });
        if discard {
            assert_eq!(result.unwrap().discarded, [1]);
            assert_eq!(at, None);
        } else {
            assert!(result.is_err());
            assert_eq!(at, Some((1, 0)));
        }
    }
}

fn signalled(bottom: bool, next: bool) -> Signal {
    Signal::Whole(
        2,
        codec_h26x::VvcFieldInfo {
            ffi_bottom_field_flag: bottom,
            ffi_paired_with_next_field_flag: Some(next),
        },
    )
}

#[test]
fn field_pair_hidden_pictures_do_not_intervene_and_unknown_scopes_do_not_prove_pairs() {
    for middle in [None, Some(Signal::Partial), Some(Signal::Frame)] {
        let mut dpb = Dpb::default();
        let mut first = picture(0);
        first.field = signalled(false, true);
        first.limits.reorder = 0;
        store(&mut dpb, first.clone()).unwrap();
        let interim = Picture {
            poc: 1,
            output: middle.is_some(),
            field: middle.unwrap_or_else(|| signalled(false, false)),
            ..first.clone()
        };
        let result = store(&mut dpb, interim);
        if matches!(middle, Some(Signal::Frame)) {
            assert!(result.is_err());
            continue;
        }
        result.unwrap();
        let second = Picture {
            poc: 2,
            field: signalled(middle.is_none(), false),
            ..first
        };
        store(&mut dpb, second).unwrap();
    }
}

#[test]
fn field_pair_never_links_two_clvs_of_a_layer_with_queued_output() {
    let mut dpb = Dpb::default();
    let mut first = picture(0);
    first.field = signalled(false, true);
    let layer = first.layer;
    assert_eq!(
        store(&mut dpb, first.clone()).unwrap().output,
        VvcPictureOutput::Implicit
    );
    dpb.start_layer(layer).unwrap();
    let second = Picture {
        poc: 1,
        field: signalled(true, false),
        ..first
    };
    let mut batch = VvcOutputBatch::new(&second, 0);
    assert!(matches!(
        dpb.store(
            &second,
            1,
            &mut batch,
            Default::default(),
            Default::default()
        ),
        Err(OutputError::Signal {
            id: 0,
            signal: VvcOrderSignal::FieldPair(2),
            ..
        })
    ));
}

fn grouped() -> Vec<VvcNalUnit> {
    let mut n = nals(include_bytes!("../../../tests/vtm-grouped.vvc"));
    n[2] = edit(&n[2], |vps| {
        vps[8] &= !0x80;
        vps[12] &= !0x80;
    });
    for i in [3, 8] {
        n[i] = edit(&n[i], |sps| {
            sps[4] &= !0x80;
            sps[109] |= 1;
        });
    }
    n
}

#[test]
fn field_pair_separates_equal_pocs_and_attributes_a_nested_source_in_another_pu() {
    for nested in [false, true] {
        let mut units = grouped()[..18].to_vec();
        if nested {
            // sn_all_layers_flag. Only layer 1 has a parity conflict.
            units.insert(
                14,
                nal(
                    VvcNaluType::PrefixSeiNut,
                    &[133, 4, 0x30, 168, 1, BOTTOM_SECOND, 0x80],
                ),
            );
        } else {
            units.insert(16, field(1, TOP_SECOND));
            units.insert(14, field(0, BOTTOM_SECOND));
        }
        units.insert(11, field(1, BOTTOM_FIRST));
        units.insert(6, field(0, TOP_FIRST));
        units.push(nal(VvcNaluType::EobNut, &[]));
        let aus = layered::projected(units);
        let mut order = VvcLayeredOutputOrder::default();
        order.observe_au(&aus[0], &[0, 1]).unwrap();
        let mut at = None;
        let result = order.observe_au_tracked(&aus[1], &[2, 3], |id, signal| {
            at = Some((id, original_nal(signal)));
        });
        if nested {
            assert!(result.is_err());
            assert_eq!(at, Some((3, 1)));
            assert_eq!(aus[1].units()[1].0.header().nuh_layer_id, VvcLayerId::BASE);
            assert_eq!(order.retained_references().count(), 0);
        } else {
            assert!(result.is_ok());
            assert_eq!(at, None);
        }
    }
}

#[test]
fn field_pair_selection_handoff_retains_the_old_au_source_until_bump_or_discard() {
    let mut units = grouped()[..13].to_vec();
    units.insert(11, field(1, TOP_SECOND));
    units.insert(6, field(0, UNPAIRED));
    let aus = layered::projected(units);
    let mut layered = VvcLayeredOutputOrder::default();
    layered.observe_au(&aus[0], &[4, 5]).unwrap();
    for discard in [false, true] {
        let mut following = nals(&VTM[..306]);
        if discard {
            following[5] = edit(&following[5], |idr| idr[2] |= 0x08);
        }
        let mut order = VvcOutputOrder::from_pending_output(layered.clone().into_pending_output());
        let mut at = None;
        let result = order.observe_tracked(&assemble(following)[0], 6, |id, signal| {
            at = Some((id, original_nal(signal)));
        });
        if discard {
            assert_eq!(result.unwrap().discarded, [4, 5]);
            assert_eq!(at, None);
        } else {
            assert!(result.is_err());
            assert_eq!(at, Some((5, 12)));
            assert_eq!(aus[0].units()[12].0, field(1, TOP_SECOND));
        }
    }
}

#[test]
fn field_pair_keeps_the_omitted_ffi_source_after_discarding_a_reserved_nal() {
    use crate::access::{VvcAccessUnitSplitter, VvcLayerSurvey, VvcOlsSelection};
    let mut units = grouped()[..13].to_vec();
    let mut body = [42, 1, 0x55].repeat(4096);
    body.extend([168, 1, TOP_SECOND, 0x80]);
    let omitted = VvcNalUnit::try_new(field(1, TOP_SECOND).header(), body.into()).unwrap();
    units.insert(11, omitted.clone());
    units.insert(6, field(0, UNPAIRED));
    units.push(nal(VvcNaluType::EobNut, &[]));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let mut splitter = VvcAccessUnitSplitter::default();
    let mut input = Vec::new();
    for (i, unit) in units.into_iter().enumerate() {
        input.extend(splitter.push(unit, i).unwrap());
    }
    input.extend(splitter.finish().unwrap());
    assert_eq!(input.len(), 1);
    let source = input.pop().unwrap();
    let VvcOlsSelection::Layered(plan) = survey.select_ols(&source, None, None).unwrap() else {
        panic!()
    };
    let mut reader = plan.assembler().unwrap();
    let mut output = Vec::new();
    for (n, tag) in plan.extract_au(source).unwrap() {
        if n == omitted {
            let ignored = nal(VvcNaluType::RsvVcl4, &[0x80]);
            assert!(reader.push(ignored, tag.clone()).unwrap().is_none());
        }
        output.extend(reader.push(n, tag).unwrap());
    }
    output.extend(reader.finish().unwrap());
    assert_eq!(output.len(), 1);
    let au = output.pop().unwrap();
    assert_eq!(au.units()[12].0, omitted);
    let mut at = None;
    let result = VvcLayeredOutputOrder::default().observe_au_tracked(&au, &[1, 2], |id, signal| {
        at = Some((id, original_nal(signal)));
    });
    assert!(result.is_err());
    assert_eq!(at, Some((2, 12)));
}
