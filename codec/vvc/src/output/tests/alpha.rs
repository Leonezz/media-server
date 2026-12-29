//! H.274 §8.23.2. ACI persists per target layer in output order.
use super::{drap::prefix, stream_with_updates as stream, *};
use VvcAlphaSampleEnd::{EndOfBitstream, EndOfClvs, ReplacedBy};
use VvcAlphaSampleEvent::{Activated, Ended};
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
        if discard {
            assert!(batch.alpha_samples.is_empty());
        } else {
            assert_eq!(batch.alpha_samples.len(), 6);
            assert!(matches!(batch.alpha_samples.last(), Some(Ended {
                samples, reason: EndOfClvs(layer)
            }) if samples.id == 5 && layer.get() == 0));
        }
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

// SDI lists the auxiliary first, linked to the primary by index 1.
const REVERSED: &[u8] = &[208, 6, 5, 0, 4, 0, 0x41, 0];

fn sample_events(stream: &[u8], sdi: &[u8], aci: bool) -> Vec<VvcAlphaSampleEvent<usize>> {
    let mut units = nals(stream);
    if aci {
        units.insert(14, prefix(0, CANCEL.to_vec()));
    }
    units.insert(
        6,
        prefix(
            0,
            if aci {
                [sdi, KEEP].concat()
            } else {
                sdi.to_vec()
            },
        ),
    );
    units.push(nal(VvcNaluType::EobNut, &[]));
    let mut order = VvcLayeredOutputOrder::default();
    let mut events = Vec::new();
    for (i, au) in layered::projected(units).iter().enumerate() {
        let batches = order.observe_au(au, &[2 * i, 2 * i + 1]).unwrap();
        for pu in batches {
            events.extend(pu.batch.alpha_samples);
        }
    }
    events
}

#[test]
fn alpha_sample_identity_comes_only_from_released_pictures_not_from_aci() {
    let grouped = include_bytes!("../../../tests/vtm-grouped.vvc");
    for (sdi, layer) in [(SDI, 1), (REVERSED, 0)] {
        let events = sample_events(grouped, sdi, false);
        // Both layers have the same POC at each bump. The sample events
        // remain about auxiliary outputs even if the primary comes second.
        assert_eq!(events, sample_events(grouped, sdi, true));
        assert_eq!(events.len(), 6);
        for (poc, pair) in events.as_chunks::<2>().0.iter().enumerate() {
            let [Activated(active), Ended { samples, reason }] = pair else {
                panic!()
            };
            assert_eq!(active, samples);
            assert_eq!(samples.id, 2 * poc + layer);
            assert_eq!(usize::from(samples.layer_id.get()), layer);
            assert!(
                samples
                    .associated_primary_layers()
                    .map(|p| usize::from(p.get()))
                    .eq([1 - layer])
            );
            assert_eq!(
                *reason,
                if poc == 2 {
                    EndOfBitstream
                } else {
                    ReplacedBy(samples.id + 2)
                }
            );
        }
    }
    // No layer 3 in this OLS, or contradictory roles for layer 0.
    for sdi in [[208, 6, 5, 0, 4, 0, 0x43, 0], [208, 6, 5, 0, 4, 0, 0x40, 0]] {
        assert!(sample_events(grouped, &sdi, false).is_empty());
    }
    let hidden_base = include_bytes!("../../../tests/vtm-ilrp.vvc");
    assert!(sample_events(hidden_base, REVERSED, false).is_empty());
}

#[test]
fn every_associated_clvs_ends_samples_and_queued_old_outputs_cannot_revive_them() {
    let a = VvcLayerId::try_from(3).unwrap();
    let mut dpb = Dpb::default();
    let queue = |dpb: &mut Dpb<usize>, poc: i32, id, reorder| {
        let mut p = picture(poc);
        p.layer = a;
        p.limits.capacity = 6;
        p.limits.reorder = reorder;
        let mut batch = VvcOutputBatch::new(&p, 1);
        dpb.store(
            &p,
            id,
            &mut batch,
            Default::default(),
            crate::access::OutputSignals {
                alpha_primaries: 1 | (1 << 5),
                ..Default::default()
            },
        )
        .unwrap();
        batch
    };
    // POC 2 is queued before POC 1 and remains pending across a
    // CLVS restart in the second primary. An unrelated CLVSS is inert.
    assert!(queue(&mut dpb, 2, 21, 2).alpha_samples.is_empty());
    let pushed = queue(&mut dpb, 1, 22, 1);
    let [Activated(old)] = pushed.alpha_samples.as_slice() else {
        panic!()
    };
    assert_eq!(old.id, 22);
    assert!(
        old.associated_primary_layers()
            .map(VvcLayerId::get)
            .eq([0, 5])
    );
    for layer in [0, 3, 5] {
        let mut copy = dpb.clone();
        let mut events = Vec::new();
        copy.end_alpha_layers(1 << 2, &mut events);
        assert!(events.is_empty());
        copy.end_alpha_layers(1 << layer, &mut events);
        let reason = EndOfClvs(VvcLayerId::try_from(layer).unwrap());
        assert_eq!(
            events,
            [Ended {
                samples: *old,
                reason
            }]
        );
        let mut batch = queue(&mut copy, 3, 23, 0);
        let [
            Activated(prior),
            Ended {
                samples,
                reason: cause,
            },
            Activated(new),
        ] = batch.alpha_samples.as_slice()
        else {
            panic!()
        };
        assert_eq!(samples, prior);
        assert_eq!((prior.id, *cause, new.id), (21, reason, 23));
        copy.end_bitstream(a, &mut batch).unwrap();
        assert!(matches!(batch.alpha_samples.last(), Some(Ended {
            samples, reason: EndOfBitstream
        }) if samples.id == 23));
    }
}

#[test]
fn eos_at_the_end_of_another_pu_uses_its_own_layer_without_forcing_output() {
    for layer in [VvcLayerId::BASE, VvcLayerId::try_from(1).unwrap()] {
        let mut units = grouped();
        let mut h = VvcNaluHeader::new(VvcNaluType::EosNut);
        h.nuh_layer_id = layer;
        // EOS follows layer 1 in both variants, including when it
        // terminates the primary in layer 0.
        units.push(VvcNalUnit::try_new(h, Bytes::new()).unwrap());
        let mut order = VvcLayeredOutputOrder::default();
        for (i, au) in layered::projected(units).iter().enumerate() {
            let batches = order.observe_au(au, &[2 * i, 2 * i + 1]).unwrap();
            assert!(batches.iter().all(|pu| pu.batch.alpha_samples.is_empty()));
        }
        let mut next = VvcOutputOrder::from_pending_output(order.into_pending_output());
        let batch = next.observe(&assemble(nals(VTM))[0], 6).unwrap();
        assert_eq!(batch.before, [0, 1, 2, 3, 4, 5]);
        assert_eq!(batch.alpha_samples.len(), 6);
        for (poc, pair) in batch.alpha_samples.as_chunks::<2>().0.iter().enumerate() {
            let [Activated(active), Ended { samples, reason }] = pair else {
                panic!()
            };
            assert_eq!(active, samples);
            assert_eq!(samples.id, 2 * poc + 1);
            assert_eq!(*reason, EndOfClvs(layer));
        }
    }
}

#[test]
fn a_removed_primary_or_its_eos_cannot_be_inferred_in_the_selected_ols() {
    // VTM 24.0 chain 0 -> 2 -> 3. OLS 1 contains 0 and 2 (output).
    // Layer 2 is Alpha, associated with index zero, or with both
    // primary indices 0 and 2 (layers 0 and 3).
    let stream = include_bytes!("../../../tests/vtm-ilrp-chain.vvc");
    let single = [208, 8, 9, 0, 0, 32, 16, 0, 12, 2];
    let both = [208, 9, 9, 0, 0, 32, 16, 64, 8, 48, 8];
    for (sdi, end, mask) in [(&single[..], 3, 0), (&single, 0, 0b101), (&both, 3, 0)] {
        let mut units = nals(stream);
        units.insert(6, prefix(0, sdi.to_vec()));
        let mut h = VvcNaluHeader::new(VvcNaluType::EosNut);
        h.nuh_layer_id = VvcLayerId::try_from(end).unwrap();
        units.push(VvcNalUnit::try_new(h, Bytes::new()).unwrap());
        let op = crate::access::VvcOperatingPoint::try_new(1, 0).unwrap();
        let aus = layered::projected_at(units, Some(op));
        assert_eq!(aus.last().unwrap().ended_layers, mask);
        let mut order = VvcLayeredOutputOrder::default();
        let mut events = Vec::new();
        for (i, au) in aus.iter().enumerate() {
            assert!(au.pictures().map(|p| p.layer_id().get()).eq([0, 2]));
            let batches = order.observe_au(au, &[2 * i, 2 * i + 1]).unwrap();
            for pu in batches {
                events.extend(pu.batch.alpha_samples);
            }
        }
        if sdi == single && end == 3 {
            // An already active identity must expire even if both pending
            // replacements are suppressed by the next CVSS.
            let mut first = nals(&VTM[..306]);
            first[5] = edit(&first[5], |idr| idr[2] |= 0x08);
            let mut skip = VvcOutputOrder::from_pending_output(order.clone().into_pending_output());
            let batch = skip.observe(&assemble(first)[0], 6).unwrap();
            assert_eq!(batch.discarded, [3, 5]);
            assert!(matches!(batch.alpha_samples.as_slice(),
                [Ended { samples, reason: EndOfClvs(VvcLayerId::BASE) }] if samples.id == 1));
        }
        let mut next = VvcOutputOrder::from_pending_output(order.into_pending_output());
        let batch = next.observe(&assemble(nals(VTM))[0], 6).unwrap();
        // The original output order has already released the first
        // auxiliary picture. The other two remain queued across selection.
        let delivered = if sdi == both {
            0
        } else if end == 0 {
            2
        } else {
            1
        };
        assert_eq!(events.len(), delivered);
        events.extend(batch.alpha_samples);
        if sdi == both {
            // A missing associated CLVS leaves persistence unproven.
            assert!(events.is_empty());
        } else {
            assert_eq!(events.len(), 6);
            for (i, pair) in events.as_chunks::<2>().0.iter().enumerate() {
                let [Activated(active), Ended { samples, reason }] = pair else {
                    panic!()
                };
                assert_eq!(active, samples);
                assert_eq!((active.id, active.layer_id.get()), (2 * i + 1, 2));
                let expected = if end == 0 || i == 2 {
                    EndOfClvs(VvcLayerId::BASE)
                } else {
                    ReplacedBy(active.id + 2)
                };
                assert_eq!(*reason, expected);
            }
        }
    }
}

#[test]
fn two_alpha_layers_at_identical_output_times_never_replace_each_other() {
    let mut units = nals(include_bytes!("../../../tests/vtm-ilrp-chain.vvc"));
    // Primary 0, two separate Alpha pictures in layers 2 and 3.
    units.insert(
        6,
        prefix(0, vec![208, 10, 9, 0, 0, 32, 16, 0, 12, 4, 0, 32]),
    );
    units.push(nal(VvcNaluType::EobNut, &[]));
    let mut order = VvcLayeredOutputOrder::default();
    let mut active = Vec::new();
    let mut ended = Vec::new();
    for (i, au) in layered::projected(units).iter().enumerate() {
        for pu in order
            .observe_au(au, &[3 * i, 3 * i + 1, 3 * i + 2])
            .unwrap()
        {
            for event in pu.batch.alpha_samples {
                match event {
                    Activated(s) => active.push((s.id, s.layer_id.get())),
                    Ended { samples, reason } => ended.push((samples.id, reason)),
                }
            }
        }
    }
    assert_eq!(active, [(1, 2), (2, 3), (4, 2), (5, 3), (7, 2), (8, 3)]);
    assert_eq!(
        ended,
        [
            (1, ReplacedBy(4)),
            (2, ReplacedBy(5)),
            (4, ReplacedBy(7)),
            (5, ReplacedBy(8)),
            (7, EndOfBitstream),
            (8, EndOfBitstream)
        ]
    );
}

#[test]
fn a_sparse_au_cannot_reactivate_samples_after_the_primary_ended() {
    let stream = nals(include_bytes!("../../../tests/vtm-grouped.vvc"));
    let mut units = stream[..13].to_vec();
    units.insert(6, prefix(0, SDI.to_vec()));
    // End primary 0, then retain only the next picture of layer 1.
    units.push(nal(VvcNaluType::EosNut, &[]));
    units.extend([13, 16, 17].map(|i| stream[i].clone()));
    units.push(nal(VvcNaluType::EobNut, &[]));
    let aus = layered::projected(units);
    let mut order = VvcLayeredOutputOrder::default();
    order.observe_au(&aus[0], &[0, 1]).unwrap();
    let released = order.observe_au(&aus[1], &[2]).unwrap();
    let batch = &released[0].batch;
    assert_eq!(batch.output, VvcPictureOutput::Immediate);
    assert_eq!(batch.before, [0, 1]);
    let [Activated(active), Ended { samples, reason }] = batch.alpha_samples.as_slice() else {
        panic!()
    };
    assert_eq!(samples, active);
    assert_eq!(samples.id, 1);
    assert_eq!(*reason, EndOfClvs(VvcLayerId::BASE));
}
