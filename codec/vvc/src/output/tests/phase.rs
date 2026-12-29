//! H.274 §8.29.2. The VTM indications in these tests correspond to a
//! full 1/2 by 255/256 phase and a reduced 0/1 by 1/1 phase.
use super::{drap::prefix, stream_with_updates as stream, *};
use VvcDisplayState::{Signalled, Unknown};
use codec_h26x::VvcPhaseIndication;
const FULL: &[u8] = &[212, 4, 1, 1, 255, 255];
const HALF: &[u8] = &[212, 4, 0, 0, 1, 0];
const RPR: &[u8] = include_bytes!("../../../tests/vtm-rpr-p.vvc");
const TIMING: &[u8] = include_bytes!("../../../tests/vtm-shutter-timing.vvc");

fn events(aus: &[VvcAccessUnit]) -> Vec<VvcDisplayOutput<usize, VvcPhaseIndication>> {
    let mut order = VvcOutputOrder::default();
    let mut out = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        out.extend(order.observe(au, i).unwrap().phase_indication);
    }
    for e in &out {
        let s = e.source;
        assert_eq!(
            aus[s.id].phase_indication_update(),
            Some((s.nal, s.rbsp_offset))
        );
    }
    out
}

#[test]
fn each_cropped_grid_resumes_its_own_phase_after_rpr() {
    let aus = stream(RPR, &[FULL, HALF], true);
    assert!(aus.iter().map(|au| au.config().width()).eq([192, 96, 192]));
    let out = events(&aus);
    assert!(
        out.iter()
            .map(|e| (e.id, e.source.id))
            .eq([(0, 0), (1, 1), (2, 0)])
    );
    let Signalled(pi) = out[2].state else {
        panic!()
    };
    assert_eq!(pi.pi_ver_phase_den_minus1, 255);
    assert_eq!(out[0].state, out[2].state);
    assert_ne!(out[0].state, out[1].state);
    let out = events(&stream(RPR, &[FULL], true));
    assert!(out.iter().map(|e| (e.id, e.source.id)).eq([(0, 0), (2, 0)]));
}

#[test]
fn a_later_decoded_declaration_applies_at_output_and_an_unreleased_one_does_not() {
    let out = events(&stream(TIMING, &[FULL, &[], HALF], true));
    assert!(
        out.iter()
            .map(|e| (e.id, e.source.id))
            .eq([(0, 0), (2, 2), (1, 2)])
    );
    let source = stream(TIMING, &[FULL, HALF, &[]], false);
    let mut dpb = Dpb::default();
    let mut seen = Vec::new();
    for (i, au) in source.iter().enumerate() {
        let mut pic = picture(i as i32);
        pic.output = i != 1;
        pic.limits.reorder = 0;
        let mut batch = VvcOutputBatch::new(&pic, 1);
        dpb.store(&pic, i, &mut batch, Default::default(), au.output_signals())
            .unwrap();
        seen.extend(batch.phase_indication);
    }
    assert!(
        seen.iter()
            .map(|e| (e.id, e.source.id))
            .eq([(0, 0), (2, 0)])
    );
}

#[test]
fn a_subpicture_phase_is_not_a_full_phase_even_after_omission() {
    let mut raw = [42, 1, 0x59].repeat(4096);
    raw.extend([133, 8, 0x5a, 0xe0]);
    raw.extend(HALF);
    let mut units = nals(include_bytes!("../../../tests/vtm-subpic-id31.vvc"));
    units.insert(2, prefix(0, raw));
    units.push(nal(VvcNaluType::EobNut, &[]));
    let out = events(&assemble(units));
    assert_eq!(out.len(), 2);
    assert!(
        out.iter().all(|e| e.state == Unknown
            && e.source.id == 0
            && e.source.rbsp_offset == 4096 * 3 + 6)
    );
}

#[test]
fn only_the_selected_output_layer_inherits_the_nested_phase() {
    use crate::access::VvcAccessUnitSplitter;
    let mut units = nals(include_bytes!("../../../tests/vtm-ilrp.vvc"));
    units.insert(6, prefix(0, [&[133, 7, 0x30][..], FULL].concat()));
    units.push(nal(VvcNaluType::EobNut, &[]));
    let mut splitter = VvcAccessUnitSplitter::default();
    let first = units
        .iter()
        .enumerate()
        .find_map(|(i, n)| splitter.push(n.clone(), i).unwrap())
        .unwrap();
    let mut order = VvcLayeredOutputOrder::default();
    let mut out = Vec::new();
    let aus = layered::projected(units);
    for (i, au) in aus.iter().enumerate() {
        for pu in au.pictures() {
            assert_eq!(
                pu.phase_indication_update(),
                au.phase_indication_update(pu.layer_id())
            );
            if i == 0 {
                assert_eq!(first.phase_indication_update(pu.layer_id()), Some((6, 5)));
            }
        }
        for pu in order.observe_au(au, &[2 * i, 2 * i + 1]).unwrap() {
            out.extend(pu.batch.phase_indication);
        }
    }
    assert!(
        out.iter()
            .map(|e| (e.id, e.source.id))
            .eq([(1, 1), (3, 1), (5, 1)])
    );
    let s = out[0].source;
    assert_eq!(
        aus[0].pictures().nth(1).unwrap().phase_indication_update(),
        Some((s.nal, s.rbsp_offset))
    );
}

#[test]
fn a_later_clvs_does_not_reuse_an_identically_sized_grid() {
    let mut units = reordered();
    units.insert(5, prefix(0, FULL.to_vec()));
    units.push(nal(VvcNaluType::EosNut, &[]));
    units.extend(nals(&VTM[..306]));
    units.push(nal(VvcNaluType::EobNut, &[]));
    let aus = assemble(units);
    assert_eq!(aus[0].config().width(), aus[3].config().width());
    assert_eq!(aus[0].config().height(), aus[3].config().height());
    let out = events(&aus);
    assert!(out.iter().map(|e| e.id).eq([0, 2, 1]));
    assert!(out.iter().all(|e| e.source.id == 0));
}
