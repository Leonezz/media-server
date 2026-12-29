//! H.274 §8.23.2. ACI persists per target layer in output order.
use super::{drap::prefix, stream_with_updates as stream, *};
use VvcAlphaState::{Cancelled, Signalled, Unknown};
use codec_h26x::{VvcAlphaChannel, VvcAlphaUse};

// SDI layers 0 (primary) and 1 (AUX_ALPHA referring to index 0).
const SDI: &[u8] = &[208, 6, 5, 0, 0, 16, 16, 0];
const KEEP: &[u8] = &[165, 4, 4, 0, 32, 5];
const CANCEL: &[u8] = &[165, 1, 0xc0];
const CHANNEL: VvcAlphaChannel = VvcAlphaChannel {
    alpha_channel_use_idc: VvcAlphaUse::Straight,
    alpha_channel_bit_depth_minus8: 2,
    alpha_transparent_value: 0,
    alpha_opaque_value: 1024,
    alpha_channel_incr_flag: true,
    alpha_channel_clip_type_flag: None,
};

fn release(aus: &[VvcAccessUnit]) -> Vec<VvcAlphaOutput<usize>> {
    let mut order = VvcOutputOrder::default();
    let mut events = Vec::new();
    for (id, au) in aus.iter().enumerate() {
        events.extend(order.observe(au, id).unwrap().alpha_channel);
    }
    for event in &events {
        let s = event.source;
        assert_eq!(
            aus[s.id].alpha_channel_update(),
            Some((s.nal, s.rbsp_offset))
        );
    }
    events
}

#[test]
fn an_omitted_aci_replaces_prior_state_at_release_and_reserved_use_is_ignored() {
    // Coded POCs 7, 3, 1, 0, 2, 5, 4, 6, 11, 9, 8, 10.
    // POC 1 was already queued when POC 0 supplied a valid declaration.
    let mut delayed = [42, 1, 0x59].repeat(4096);
    delayed.extend([133, 7, 0x30]);
    delayed.extend(KEEP);
    delayed.extend(KEEP);
    let premultiplied = [165, 4, 20, 0, 32, 5];
    let updates: &[&[u8]] = &[
        SDI,
        &premultiplied,
        &[165, 4, 0x70, 0, 0x7f, 0xd0],
        &delayed,
        &[165, 0],
        CANCEL,
        &[],
        &[],
        &[],
        &[],
        KEEP,
    ];
    let aus = stream(VVENC_B, updates, true);
    let events = release(&aus);
    let first = Signalled(CHANNEL);
    let next = Signalled(VvcAlphaChannel {
        alpha_channel_use_idc: VvcAlphaUse::Premultiplied,
        ..CHANNEL
    });
    assert!(events.iter().map(|e| (e.id, e.source.id, e.state)).eq([
        (3, 3, first),
        (2, 3, first),
        (4, 3, first),
        (1, 1, next),
        (6, 1, next),
        (5, 5, Cancelled),
        (10, 10, first),
        (9, 10, first),
        (11, 10, first),
        (8, 10, first)
    ]));
    assert_eq!(events[0].source.rbsp_offset, 3 * 4096 + 5);
    assert_eq!(release(&stream(VVENC_B, updates, false)), events[..6]);
}

fn grouped() -> Vec<VvcNalUnit> {
    // VTM 24.0: insert before source bytes 196 and 649. DecoderApp
    // verifies all six DPHs and outputs both original layer planes.
    let mut units = nals(include_bytes!("../../../tests/vtm-grouped.vvc"));
    units.insert(14, prefix(0, CANCEL.to_vec()));
    units.insert(6, prefix(0, [SDI, &[133, 7, 0x30], KEEP].concat()));
    units
}

#[test]
fn grouped_aci_carries_its_own_target_id_and_a_separate_au_carrier() {
    let mut units = grouped();
    units.push(nal(VvcNaluType::EobNut, &[]));
    let aus = layered::projected(units);
    let mut order = VvcLayeredOutputOrder::default();
    let mut events = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        for pu in order.observe_au(au, &[2 * i, 2 * i + 1]).unwrap() {
            events.extend(pu.batch.alpha_channel);
        }
    }
    let active = Signalled(CHANNEL);
    assert!(events.iter().map(|e| (e.id, e.source.id, e.state)).eq([
        (0, 0, active),
        (1, 1, active),
        (2, 2, Cancelled),
        (3, 1, active),
        (5, 1, active),
    ]));
    for event in events {
        let s = event.source;
        let au = &aus[s.id / 2];
        let pu = au.pictures().nth(s.id % 2).unwrap();
        assert_eq!(
            pu.alpha_channel_update(),
            au.alpha_channel_update(pu.layer_id())
        );
        assert_eq!(pu.alpha_channel_update(), Some((s.nal, s.rbsp_offset)));
        if s.id == 1 {
            assert!(s.nal < pu.unit_range().start);
        }
        assert_eq!(
            (s.nal, s.rbsp_offset),
            if s.id == 2 { (1, 2) } else { (6, 13) }
        );
    }
}

#[test]
fn a_partial_aci_has_provenance_but_never_identifies_a_whole_picture_model() {
    for restart in [false, true] {
        let mut units = nals(include_bytes!("../../../tests/vtm-subpic-id31.vvc"));
        if restart {
            units.insert(6, prefix(0, CANCEL.to_vec()));
        }
        let partial = [133, 8, 0x5a, 0xe0, 165, 4, 0, 0, 0x80, 0x78];
        units.insert(2, prefix(0, [SDI, &partial].concat()));
        units.push(nal(VvcNaluType::EobNut, &[]));
        let events = release(&assemble(units));
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].state, Unknown);
        assert_eq!(
            events[0].source,
            VvcSeiSource {
                id: 0,
                nal: 2,
                rbsp_offset: 14
            }
        );
        if restart {
            assert_eq!(events[1].state, Cancelled);
            assert_eq!(events[1].source.id, 1);
        } else {
            assert_eq!(events[1].state, Unknown);
            assert_eq!(events[1].source, events[0].source);
        }
    }
}

#[test]
fn hidden_changes_and_discarded_generations_cannot_leak_alpha() {
    let mut old = VvcLayeredOutputOrder::default();
    for (i, au) in layered::projected(grouped()).iter().enumerate() {
        let batches = old.observe_au(au, &[2 * i, 2 * i + 1]).unwrap();
        assert!(batches.iter().all(|p| p.batch.alpha_channel.is_empty()));
    }
    for discard in [false, true] {
        let mut order = VvcOutputOrder::from_pending_output(old.clone().into_pending_output());
        let mut first = nals(&VTM[..306]);
        if discard {
            first[5] = edit(&first[5], |idr| idr[2] |= 0x08);
        }
        let batch = order.observe(&assemble(first)[0], 6).unwrap();
        let expected: &[usize] = if discard { &[] } else { &[0, 1, 2, 3, 5] };
        assert!(batch.alpha_channel.iter().map(|e| &e.id).eq(expected));
    }
    let inputs = stream(VTM, &[&[SDI, KEEP].concat(), CANCEL, &[]], false);
    let mut dpb = Dpb::default();
    let mut events = Vec::new();
    for id in 0..4 {
        let mut pic = picture(id as i32);
        pic.output = id != 1;
        pic.limits.capacity = 4;
        pic.limits.reorder = if id == 3 { 0 } else { 3 };
        if id == 3 {
            dpb.start_layer(pic.layer).unwrap();
        }
        let mut batch = VvcOutputBatch::new(&pic, 1);
        dpb.store(
            &pic,
            id,
            &mut batch,
            Default::default(),
            inputs[id.min(2)].output_signals(),
        )
        .unwrap();
        events.extend(batch.alpha_channel);
    }
    assert!(
        events
            .iter()
            .map(|e| (e.id, e.source.id))
            .eq([(0, 0), (2, 0)])
    );
}

#[test]
fn an_already_queued_picture_checks_the_model_in_output_order_at_its_original_source() {
    let inputs = stream(VTM, &[&[SDI, KEEP].concat(), CANCEL, &[]], false);
    let (nal, _) = inputs[0].alpha_channel_update().unwrap();
    let mut first = picture(1);
    first.limits.reorder = 2;
    let next = picture(0);
    for (cancel, hidden, discard) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        first.output = !hidden;
        let mut dpb = Dpb::default();
        let mut batch = VvcOutputBatch::new(&first, 1);
        let mut later = inputs[if cancel { 1 } else { 2 }].output_signals();
        // The target remains ten-bit. Simulate a peer-only CLVSS whose
        // new SPS rules out the remaining ten-bit candidate, as produced
        // by AlphaDepths::bind for an explicitly associated primary.
        assert_eq!(later.alpha_conflicts, 0xfb);
        later.alpha_conflicts |= 1 << 2;
        dpb.store(&first, 71, &mut batch, Default::default(), later)
            .unwrap();
        dpb.store(
            &next,
            43,
            &mut batch,
            Default::default(),
            inputs[0].output_signals(),
        )
        .unwrap();
        assert_eq!(batch.alpha_channel.len(), usize::from(!hidden));
        let mut released = VvcOutputBatch::new(&next, 1);
        let result = dpb.start_sequence(discard, &mut released);
        if cancel || hidden || discard {
            result.unwrap();
            assert_eq!(released.alpha_channel.len(), usize::from(cancel || hidden));
            if cancel {
                assert_eq!(released.alpha_channel[0].state, Cancelled);
            }
        } else {
            let mut at = None;
            result
                .unwrap_err()
                .report(|id, signal| at = Some((id, signal)));
            assert_eq!(at, Some((43, VvcOrderSignal::AlphaChannel(nal))));
            assert!(released.alpha_channel.is_empty());
        }
    }
}
