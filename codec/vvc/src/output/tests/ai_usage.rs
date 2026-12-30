//! H.274 V4 §8.38.2. VTM 24.0 --SEIAUREnabled prefix messages.
use super::{drap::prefix, stream_with_updates as stream, *};
use crate::access::{
    VvcAccessUnitSplitter, VvcExtractionSource, VvcLayerSurvey, VvcOperatingPoint,
};
use VvcDisplayState::{Cancelled, Signalled, Unknown};
use codec_h26x::VvcAiUsageSummary;

const KEEP: &[u8] = &[225, 7, 0x5a, 0x80, 2, 0x9a, 0x68, 0, 0x46];
const ONCE: &[u8] = &[225, 4, 0x25, 0x80, 7, 0xa0];
const CONTEXT_ZERO: &[u8] = &[225, 4, 0x64, 0x80, 0, 0x60];
const DUPLICATE: &[u8] = &[225, 6, 0x52, 0x80, 0, 0xd4, 0, 9];
const CANCEL: &[u8] = &[225, 1, 0xc0];
const TIMING: &[u8] = include_bytes!("../../../tests/vtm-shutter-timing.vvc");

fn events(aus: &[VvcAccessUnit]) -> Vec<VvcDisplayOutput<usize, VvcAiUsageSummary>> {
    let mut order = VvcOutputOrder::default();
    let mut out = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        out.extend(order.observe(au, i).unwrap().ai_usage_restrictions);
    }
    for e in &out {
        let s = e.source;
        assert_eq!(aus[s.id].ai_usage_update(), Some((s.nal, s.rbsp_offset)));
        let crate::VvcSyntax::Sei(m) = aus[s.id].units()[s.nal].0.syntax() else {
            panic!()
        };
        let group = m
            .layer_payloads(0)
            .find_map(|(h, o, _, _)| (o == s.rbsp_offset).then(|| m.ai_usage_at(h, o)).flatten())
            .unwrap();
        if e.state != Unknown {
            assert_eq!(
                e.state,
                VvcDisplayState::capture((s.nal, s.rbsp_offset, Some(group.update()))).2
            );
        }
    }
    out
}

#[test]
fn ai_usage_requests_follow_release_order_and_temporal_filtering() {
    for update in [ONCE, CANCEL] {
        let out = events(&stream(TIMING, &[KEEP, &[], update], true));
        assert!(out.iter().map(|e| (e.id, e.source.id)).eq([(0, 0), (2, 2)]));
        assert_eq!(
            out[0].state,
            Signalled(VvcAiUsageSummary {
                persistent: true,
                count: 3,
                has_reserved: false,
                omitted: false
            })
        );
        assert_eq!(
            out[1].state,
            if update == CANCEL {
                Cancelled
            } else {
                Signalled(VvcAiUsageSummary {
                    persistent: false,
                    count: 1,
                    has_reserved: false,
                    omitted: false,
                })
            }
        );
    }
    // The reserved context mask still signals a request. An invalid
    // duplicate category in another message contributes no new state.
    let out = events(&stream(TIMING, &[KEEP, DUPLICATE, CONTEXT_ZERO], true));
    assert!(
        out.iter()
            .map(|e| (e.id, e.source.id))
            .eq([(0, 0), (2, 2), (1, 2)])
    );
    assert!(matches!(out[2].state,Signalled(info) if info.has_reserved && info.count==1));
    let selected = temporal_cut(stream(TIMING, &[KEEP, &[], CANCEL], false), 4);
    assert!(
        events(&selected)
            .iter()
            .map(|e| (e.id, e.source.id))
            .eq([(0, 0), (1, 0)])
    );
    let aus = stream(TIMING, &[&[], &[], KEEP], true);
    assert!(
        events(&aus)
            .iter()
            .map(|e| (e.id, e.source.id))
            .eq([(2, 2), (1, 2)])
    );
}

#[test]
fn ai_usage_distinguishes_partial_coverage_from_omitted_messages() {
    let mut pad = [42, 1, 0x59].repeat(4096);
    for (update, n) in [(ONCE, 1), (KEEP, 2)] {
        let mut units = nals(include_bytes!("../../../tests/vtm-subpic-id31.vvc"));
        let mut raw = pad.clone();
        raw.extend([133, 5, 0x5a, 0xe0]);
        raw.extend(CANCEL);
        raw.extend([133, 2 + update.len() as u8, 0x5a, 0x60]);
        raw.extend(update);
        units.insert(2, prefix(0, raw));
        units.push(nal(VvcNaluType::EobNut, &[]));
        let out = events(&assemble(units));
        assert_eq!(out.len(), n);
        assert!(out.iter().all(|e| e.state == Unknown
            && e.source.rbsp_offset == pad.len() as u32 + if n == 1 { 6 } else { 13 }));
    }
    pad.extend(KEEP);
    let out = events(&stream(TIMING, &[&pad], true));
    assert_eq!(out.len(), 3);
    assert!(
        out.iter()
            .all(|e| e.source.id == 0 && matches!(e.state,Signalled(v) if v.omitted && v.count==3))
    );
}

#[test]
fn ai_usage_nested_sources_survive_ols_promotion_and_independent_cancellation() {
    let mut units = nals(include_bytes!("../../../tests/vtm-grouped.vvc"));
    units.insert(16, prefix(1, CANCEL.to_vec()));
    units.insert(6, prefix(0, [&[133, 10, 0x30][..], KEEP].concat()));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let mut splitter = VvcAccessUnitSplitter::default();
    for (i, n) in units[..14].iter().cloned().enumerate() {
        assert!(splitter.push(n, i).unwrap().is_none());
    }
    let raw = splitter.finish().unwrap().unwrap();
    for layer in [VvcLayerId::BASE, VvcLayerId::try_from(1).unwrap()] {
        assert_eq!(raw.ai_usage_update(layer), Some((6, 5)));
    }
    let plan = survey
        .select(&raw, Some(VvcOperatingPoint::try_new(0, 0).unwrap()), None)
        .unwrap();
    let mut assembler = plan.assembler().unwrap();
    for (n, t) in plan.extract_au(raw.units().to_vec()).unwrap() {
        assert!(assembler.push(n, t).unwrap().is_none());
    }
    let au = assembler.finish().unwrap().unwrap();
    let batch = VvcOutputOrder::default().observe(&au, 42).unwrap();
    let s = batch.ai_usage_restrictions[0].source;
    assert_eq!((s.id, s.rbsp_offset), (42, 2));
    assert_eq!(au.ai_usage_update(), Some((s.nal, s.rbsp_offset)));
    let VvcExtractionSource::Promoted(6, origins) = &au.units()[s.nal].1 else {
        panic!()
    };
    assert_eq!(origins.original_byte(s.rbsp_offset), Some(5));
    units.push(nal(VvcNaluType::EobNut, &[]));
    let mut order = VvcLayeredOutputOrder::default();
    let mut out = Vec::new();
    for (i, au) in layered::projected(units).iter().enumerate() {
        for pu in au.pictures() {
            assert_eq!(pu.ai_usage_update(), au.ai_usage_update(pu.layer_id()));
        }
        for b in order.observe_au(au, &[i * 2, i * 2 + 1]).unwrap() {
            out.extend(b.batch.ai_usage_restrictions);
        }
    }
    assert!(
        out.iter()
            .map(|e| (e.id, e.source.id))
            .eq([(0, 0), (1, 1), (2, 0), (3, 3), (4, 0)])
    );
    assert_eq!(out[3].state, Cancelled);
}

#[test]
fn ai_usage_preserves_original_bytes_for_repetition_and_drops_closed_history() {
    for (raw, valid) in [
        (KEEP.repeat(4), true),
        (KEEP.repeat(5), false),
        ([KEEP, &[133, 4, 0x30], CANCEL].concat(), false),
        ([KEEP, &[133, 10, 0x30], KEEP].concat(), true),
    ] {
        let mut units = nals(&VTM[..306]);
        units.insert(5, prefix(0, raw));
        assert_eq!(VvcAccessUnit::try_new(None, units.clone()).is_ok(), valid);
        let mut splitter = VvcAccessUnitSplitter::default();
        let result = units
            .into_iter()
            .enumerate()
            .try_for_each(|(i, n)| splitter.push(n, i).map(drop))
            .and_then(|()| splitter.finish().map(drop));
        assert_eq!(result.is_ok(), valid);
    }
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
        let expected: &[usize] = if discard { &[0, 2] } else { &[0, 2, 1] };
        assert!(out.iter().map(|e| e.id).eq(expected.iter().copied()));
        assert!(out.iter().all(|e| e.source.id == 0));
    }
}
