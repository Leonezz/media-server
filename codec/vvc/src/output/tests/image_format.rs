//! H.274 §8.40.2 and H.266 D.2.2. KEEP, ONCE and CANCEL are prefix
//! messages from VTM 24.0 --SEIIfmEnabled (XMP, Exif and cancel).
use super::{drap::prefix, stream_with_updates as stream, *};
use crate::access::VvcAccessUnitSplitter;
use VvcDisplayState::{Cancelled, Signalled, Unknown};
use codec_h26x::{VvcImageFormatRef, VvcImageFormatSummary};

const KEEP: &[u8] = b"\xe3\x1e\x65\x80urn:example:blue%20sky#view\0";
const ONCE: &[u8] = b"\xe3\x24\x38https://example.org/exif?key=value\0";
const CANCEL: &[u8] = &[227, 1, 0xc0];
const TIMING: &[u8] = include_bytes!("../../../tests/vtm-shutter-timing.vvc");

fn events(aus: &[VvcAccessUnit]) -> Vec<VvcDisplayOutput<usize, VvcImageFormatSummary>> {
    let mut order = VvcOutputOrder::default();
    let mut out = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        out.extend(order.observe(au, i).unwrap().image_format_metadata);
    }
    for event in &out {
        let s = event.source;
        assert_eq!(
            aus[s.id].image_format_update(),
            Some((s.nal, s.rbsp_offset))
        );
        let crate::VvcSyntax::Sei(messages) = aus[s.id].units()[s.nal].0.syntax() else {
            panic!()
        };
        let group = messages
            .layer_payloads(0)
            .find_map(|(h, off, _, _)| {
                (off == s.rbsp_offset)
                    .then(|| messages.image_format_at(h, off))
                    .flatten()
            })
            .unwrap();
        match event.state {
            Unknown => (),
            Cancelled => assert_eq!(group, VvcImageFormatRef::Cancelled),
            Signalled(v) => assert_eq!(group.update(), codec_h26x::VvcDisplayUpdate::Signalled(v)),
        }
    }
    out
}

#[test]
fn image_format_invalid_legacy_inline_has_no_effect_on_the_current_group() {
    // VTM 24.0 packs these 17 inline octets immediately after the
    // length. The first alignment zero mandated by H.274 V4 is a one.
    let mut bad = vec![227, 20, 0x66, 0x04, 0x60];
    bad.resize(22, 0);
    let aus = stream(TIMING, &[KEEP, &[], &bad], true);
    assert_eq!(aus[2].image_format_update(), None);
    assert!(aus[2].units().iter().any(|(n, _)| matches!(n.syntax(),
    crate::VvcSyntax::Sei(m) if m.messages.iter().any(|msg| matches!(msg.data,
        codec_h26x::SeiData::Codec(codec_h26x::VvcSeiPayload::Invalid(_))
    )))));
    assert!(
        events(&aus)
            .iter()
            .map(|e| (e.id, e.source.id))
            .eq([(0, 0), (2, 0), (1, 0)])
    );
}

#[test]
fn image_format_groups_replace_in_output_order_even_for_one_picture() {
    for update in [ONCE, CANCEL] {
        // Decode POC 2 before the declaration on POC 1.
        let out = events(&stream(TIMING, &[KEEP, &[], update], true));
        assert!(out.iter().map(|e| (e.id, e.source.id)).eq([(0, 0), (2, 2)]));
        let Signalled(keep) = out[0].state else {
            panic!()
        };
        assert_eq!(
            keep,
            VvcImageFormatSummary {
                persistent: true,
                count: 1,
                reserved: 0,
                omitted: false
            }
        );
        assert_eq!(
            out[1].state,
            if update == CANCEL {
                Cancelled
            } else {
                Signalled(VvcImageFormatSummary {
                    persistent: false,
                    ..keep
                })
            }
        );
    }
    // Type 7 is reserved. H.274 ignores only that item. No preceding XMP
    // entry can be inherited through the new group.
    let reserved = b"\xe3\x05\x62\x20x:\0";
    let out = events(&stream(TIMING, &[KEEP, &[], reserved], true));
    assert!(
        out.iter()
            .map(|e| (e.id, e.source.id))
            .eq([(0, 0), (2, 2), (1, 2)])
    );
    for e in &out[1..] {
        assert_eq!(
            e.state,
            Signalled(VvcImageFormatSummary {
                persistent: true,
                count: 1,
                reserved: 1,
                omitted: false
            })
        );
    }
    let out = events(&stream(TIMING, &[&[], &[], KEEP], true));
    assert!(out.iter().map(|e| (e.id, e.source.id)).eq([(2, 2), (1, 2)]));
    let aus = temporal_cut(stream(TIMING, &[KEEP, &[], CANCEL], false), 4);
    assert!(
        events(&aus)
            .iter()
            .map(|e| (e.id, e.source.id))
            .eq([(0, 0), (1, 0)])
    );
}

#[test]
fn image_format_sources_follow_the_selected_layer_and_complete_au() {
    for all in [false, true] {
        let mut units = nals(include_bytes!("../../../tests/vtm-ilrp.vvc"));
        let payload = if all {
            [&[133, 33, 0x30][..], KEEP].concat()
        } else {
            KEEP.to_vec()
        };
        units.insert(6, prefix(0, payload));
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
                assert_eq!(pu.image_format_update(), au.image_format_update(layer));
                let applies = all || layer == VvcLayerId::BASE;
                if i == 0 {
                    assert_eq!(
                        first.image_format_update(layer),
                        applies.then_some((6, if all { 5 } else { 2 }))
                    );
                }
                assert_eq!(pu.image_format_update().is_some(), i == 0 && applies);
            }
            for pu in order.observe_au(au, &[i * 2, i * 2 + 1]).unwrap() {
                out.extend(pu.batch.image_format_metadata);
            }
        }
        if !all {
            // Layer 0 is present as an ILRP but has no displayed picture.
            assert!(out.is_empty());
            continue;
        }
        assert!(
            out.iter()
                .map(|e| (e.id, e.source.id))
                .eq([(1, 1), (3, 1), (5, 1)])
        );
        let s = out[0].source;
        assert_eq!(
            aus[0].pictures().nth(1).unwrap().image_format_update(),
            Some((s.nal, s.rbsp_offset))
        );
        assert_eq!(*aus[0].units()[s.nal].1.original(), 6);
    }
}

#[test]
fn image_format_ols_promotion_preserves_origins_and_layer_local_cancellations() {
    use crate::access::{VvcExtractionSource, VvcLayerSurvey, VvcOperatingPoint};
    let mut units = nals(include_bytes!("../../../tests/vtm-grouped.vvc"));
    units.insert(16, prefix(1, CANCEL.to_vec()));
    units.insert(6, prefix(0, [&[133, 33, 0x30][..], KEEP].concat()));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let mut splitter = VvcAccessUnitSplitter::default();
    for (i, n) in units[..14].iter().cloned().enumerate() {
        assert!(splitter.push(n, i).unwrap().is_none());
    }
    let physical = splitter.finish().unwrap().unwrap();
    assert_eq!(physical.image_format_update(VvcLayerId::BASE), Some((6, 5)));
    let plan = survey
        .select(
            &physical,
            Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
            None,
        )
        .unwrap();
    let mut assembler = plan.assembler().unwrap();
    for (n, t) in plan.extract_au(physical.units().to_vec()).unwrap() {
        assert!(assembler.push(n, t).unwrap().is_none());
    }
    let au = assembler.finish().unwrap().unwrap();
    let batch = VvcOutputOrder::default().observe(&au, 42).unwrap();
    let event = batch.image_format_metadata[0];
    let s = event.source;
    assert_eq!((event.id, s.id, s.rbsp_offset), (42, 42, 2));
    assert_eq!(au.image_format_update(), Some((s.nal, s.rbsp_offset)));
    let VvcExtractionSource::Promoted(6, origins) = &au.units()[s.nal].1 else {
        panic!()
    };
    assert_eq!(origins.original_byte(s.rbsp_offset), Some(5));

    // When both layers are kept, cancelling layer 1 does not end layer 0.
    units.push(nal(VvcNaluType::EobNut, &[]));
    let mut order = VvcLayeredOutputOrder::default();
    let mut all = Vec::new();
    for (i, au) in layered::projected(units).iter().enumerate() {
        for b in order.observe_au(au, &[2 * i, 2 * i + 1]).unwrap() {
            all.extend(b.batch.image_format_metadata);
        }
    }
    assert!(
        all.iter()
            .map(|e| (e.id, e.source.id))
            .eq([(0, 0), (1, 1), (2, 0), (3, 3), (4, 0)])
    );
    assert_eq!(all[3].state, Cancelled);
}

#[test]
fn image_format_partial_scope_is_distinct_from_omitted_detail() {
    let pad = [42, 1, 0x59].repeat(4096);
    for update in [ONCE, KEEP] {
        let mut units = nals(include_bytes!("../../../tests/vtm-subpic-id31.vvc"));
        let mut raw = pad.clone();
        // Two disjoint subpictures. The persistent partial, if any, is
        // the source for subsequent uncertainty. Neither covers the picture.
        raw.extend([133, 5, 0x5a, 0xe0]);
        raw.extend(CANCEL);
        raw.extend([133, 2 + update.len() as u8, 0x5a, 0x60]);
        raw.extend(update);
        units.insert(2, prefix(0, raw));
        units.push(nal(VvcNaluType::EobNut, &[]));
        let out = events(&assemble(units));
        assert_eq!(out.len(), if update == KEEP { 2 } else { 1 });
        assert!(out.iter().all(|e| e.state == Unknown
            && e.source.rbsp_offset == pad.len() as u32 + if update == KEEP { 13 } else { 6 }));
    }
    let raw = [pad.as_slice(), KEEP].concat();
    let out = events(&stream(TIMING, &[&raw], true));
    assert_eq!(out.len(), 3);
    assert!(out.iter().all(|e| e.source.id == 0
        && e.source.rbsp_offset == pad.len() as u32 + 2
        && matches!(e.state,Signalled(v) if v.omitted && v.count==1)));
}

#[test]
fn image_format_conflicts_and_repetition_are_checked_before_extraction() {
    for (payload, ok) in [
        ([KEEP, &[133, 33, 0x30], KEEP].concat(), true),
        ([KEEP, &[133, 4, 0x30], CANCEL].concat(), false),
        (KEEP.repeat(4), true),
        (KEEP.repeat(5), false),
    ] {
        let mut units = nals(&VTM[..306]);
        units.insert(5, prefix(0, payload));
        assert_eq!(VvcAccessUnit::try_new(None, units.clone()).is_ok(), ok);
        let mut splitter = VvcAccessUnitSplitter::default();
        let result = units
            .into_iter()
            .enumerate()
            .try_for_each(|(i, n)| splitter.push(n, i).map(drop))
            .and_then(|()| splitter.finish().map(drop));
        assert_eq!(result.is_ok(), ok);
    }
}

#[test]
fn image_format_clvs_boundary_drains_or_discards_only_the_old_history() {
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
