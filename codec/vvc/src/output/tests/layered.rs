//! VTM 24.0 multi-layer OLSs and H.266 V4 §§8.3.2–4, C.5.2.
use super::*;
use crate::access::{
    VvcAccessUnitSplitter, VvcExtractionSource, VvcLayerSurvey, VvcLayeredAccessUnit,
    VvcOlsSelection, VvcOperatingPoint,
};

const ILRP: &[u8] = include_bytes!("../../../tests/vtm-ilrp.vvc");
const GROUPED: &[u8] = include_bytes!("../../../tests/vtm-grouped.vvc");
const SPATIAL: &[u8] = include_bytes!("../../../tests/vtm-spatial.vvc");

type Au = VvcLayeredAccessUnit<VvcExtractionSource<usize>>;

pub(super) fn projected(units: impl IntoIterator<Item = VvcNalUnit>) -> Vec<Au> {
    projected_at(units, None)
}

pub(super) fn projected_at(
    units: impl IntoIterator<Item = VvcNalUnit>,
    point: Option<VvcOperatingPoint>,
) -> Vec<Au> {
    let mut survey = VvcLayerSurvey::default();
    let mut splitter = VvcAccessUnitSplitter::default();
    let mut input = Vec::new();
    for (i, nal) in units.into_iter().enumerate() {
        survey.observe(nal.header());
        input.extend(splitter.push(nal, i).unwrap());
    }
    input.extend(splitter.finish().unwrap());
    let VvcOlsSelection::Layered(plan) = survey.select_ols(&input[0], point, None).unwrap() else {
        panic!("expected a multi-layer OLS");
    };
    let mut assembler = plan.assembler().unwrap();
    let mut output = Vec::new();
    for au in input {
        for (nal, source) in plan.extract_au(au).unwrap() {
            output.extend(assembler.push(nal, source).unwrap());
        }
    }
    output.extend(assembler.finish().unwrap());
    output
}

#[test]
fn vtm_hidden_base_is_the_actual_ilrp_even_for_an_idr_b_slice() {
    let mut order = VvcLayeredOutputOrder::default();
    let aus = projected(nals(ILRP));
    assert_eq!(aus.len(), 3);
    for (i, au) in aus.iter().enumerate() {
        let ids = [i * 2, i * 2 + 1];
        let batches = order.observe_au(au, &ids).unwrap();
        let [base, enhanced] = batches.as_slice() else {
            panic!()
        };
        assert_eq!([base.id, enhanced.id], ids);
        assert_eq!(base.layer_id, VvcLayerId::BASE);
        assert_eq!(enhanced.layer_id.get(), 1);
        assert_eq!(base.batch.poc, i as i32);
        assert_eq!(enhanced.batch.poc, base.batch.poc);
        assert_eq!(base.batch.reset, i == 0);
        assert_eq!(enhanced.batch.reset, i == 0);
        assert_eq!(base.batch.output, VvcPictureOutput::Hidden);
        assert_eq!(enhanced.batch.output, VvcPictureOutput::Implicit);
        for list in &enhanced.batch.references[0].lists {
            assert_eq!(list.iter().filter(|r| r.active).count(), 1);
            let binding = list[0];
            assert!(binding.active);
            assert_eq!(
                binding.target,
                VvcReferenceTarget::InterLayer {
                    layer_id: base.layer_id,
                    poc: base.batch.poc,
                }
            );
            assert_eq!(binding.source.id(), Some(base.id));
        }
        assert!(base.retained_references.contains(&(base.id, false)));
        assert!(enhanced.retained_references.contains(&(base.id, false)));
        assert_eq!(
            enhanced.retained_references,
            order.retained_references().collect::<Vec<_>>()
        );
    }
}

#[test]
fn vtm_equal_poc_independent_layers_resolve_only_their_own_history() {
    let mut order = VvcLayeredOutputOrder::default();
    let aus = projected(nals(GROUPED));
    assert_eq!(aus.len(), 3);
    for (i, au) in aus.iter().enumerate() {
        let ids = [2 * i, 2 * i + 1];
        let batches = order.observe_au(au, &ids).unwrap();
        for (j, pu) in batches.iter().enumerate() {
            assert_eq!(pu.id, ids[j]);
            assert_eq!(pu.batch.poc, i as i32);
            assert_eq!(pu.batch.output, VvcPictureOutput::Implicit);
            let active = pu.batch.references[0].lists[0]
                .iter()
                .filter(|r| r.active)
                .map(|r| r.source.id().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(active, (0..i).rev().map(|n| 2 * n + j).collect::<Vec<_>>());
        }
    }
}

#[test]
fn only_explicit_eob_releases_the_vtm_output_picture_lists() {
    // VTM 24.0 OPLs. The selected VPS permits 9, 15 and 11 pending
    // pictures respectively. Physical EOF is not a bumping trigger.
    for (data, tid, expected) in [
        (
            GROUPED,
            None,
            &[(0, 0), (1, 0), (0, 1), (1, 1), (0, 2), (1, 2)][..],
        ),
        (ILRP, None, &[(1, 0), (1, 1), (1, 2)]),
        (SPATIAL, Some(0), &[(1, 0)]),
        (SPATIAL, Some(2), &[(1, 0), (1, 4)]),
        (SPATIAL, Some(3), &[(1, 0), (1, 2), (1, 4)]),
        (SPATIAL, Some(4), &[(1, 0), (1, 1), (1, 2), (1, 3), (1, 4)]),
    ] {
        for end in [None, Some(VvcNaluType::EosNut), Some(VvcNaluType::EobNut)] {
            let eob = end == Some(VvcNaluType::EobNut);
            let mut units = nals(data);
            units.extend(end.map(|kind| nal(kind, &[])));
            let point = tid.map(|t| VvcOperatingPoint::try_new(1, t).unwrap());
            let aus = projected_at(units, point);
            let mut order = VvcLayeredOutputOrder::default();
            let mut output = Vec::new();
            for (i, au) in aus.iter().enumerate() {
                let ids = au
                    .pictures()
                    .map(|pu| (pu.layer_id().get(), pu.poc()))
                    .collect::<Vec<_>>();
                collect_displays(&mut output, order.observe_au(au, &ids).unwrap());
                if !eob || i + 1 != aus.len() {
                    assert!(output.is_empty());
                }
            }
            if eob {
                assert_eq!(output, expected);
                assert_eq!(order.retained_references().count(), 0);
            } else {
                assert!(order.retained_references().next().is_some());
            }
        }
    }
}

fn collect_displays<T>(output: &mut Vec<T>, batches: Vec<VvcPictureOutputBatch<T>>) {
    for pu in batches {
        assert!(pu.batch.discarded.is_empty());
        output.extend(pu.batch.before);
        if pu.batch.output == VvcPictureOutput::Immediate {
            output.push(pu.id);
        }
        output.extend(pu.batch.after);
    }
}

#[test]
fn capacity_is_checked_before_each_picture_even_inside_a_three_layer_au() {
    // VTM 24, decoding order 0, 2, 1, 3. OLS 2 contains layers 0, 2 and
    // 3, with only 2 and 3 output. Reorder limit 5 in both runs.
    let point = VvcOperatingPoint::try_new(2, 0).unwrap();
    let mut bytes = *include_bytes!("../../../tests/vtm-ilrp-chain-reordered.vvc");
    let mut order = VvcLayeredOutputOrder::default();

    // VPS dpb[1].dpb_max_dec_pic_buffering_minus1[0] at bits [350,355).
    // Undo the one-bit capacity correction to the encoder's original 6.
    bytes[44] ^= 0x20;
    let short = projected_at(nals(&bytes), Some(point));
    order.observe_au(&short[0], &[0, 1, 2]).unwrap();
    order.observe_au(&short[1], &[3, 4, 5]).unwrap();
    // §C.5.2.2: bumping POC 0 frees only its layer 2 buffer. Before
    // storing POC 1 layer 3 the DPB is full again. Bumping layer 2
    // of POC 1 frees no reference, forcing POC 2 out too early.
    assert!(matches!(
        order.observe_au(&short[2], &[6, 7, 8]),
        Err(VvcCodecError::InvalidPicture {
            reason: "picture precedes a committed output"
        })
    ));
    assert_eq!(order.retained_references().count(), 0);

    bytes[44] ^= 0x20;
    let mut units = nals(&bytes);
    units.push(nal(VvcNaluType::EobNut, &[]));
    let mut output = Vec::new();
    for (i, au) in projected_at(units, Some(point)).iter().enumerate() {
        let base = i * 3;
        collect_displays(
            &mut output,
            order.observe_au(au, &[base, base + 1, base + 2]).unwrap(),
        );
    }
    assert_eq!(output, [1, 2, 7, 8, 4, 5, 10, 11]);
    assert_eq!(order.retained_references().count(), 0);
}

#[test]
fn changed_selection_hands_only_pending_displays_to_the_new_cvss() {
    let mut layered = VvcLayeredOutputOrder::default();
    for (i, au) in projected(nals(GROUPED)).iter().enumerate() {
        layered.observe_au(au, &[2 * i, 2 * i + 1]).unwrap();
    }
    assert!(layered.retained_references().next().is_some());
    for discard in [false, true] {
        let mut following = nals(&VTM[..306]);
        if discard {
            following[5] = edit(&following[5], |idr| idr[2] |= 0x08);
        }
        let mut order = VvcOutputOrder::from_pending_output(layered.clone().into_pending_output());
        assert_eq!(order.retained_references().count(), 0);
        let batch = order.observe(&assemble(following)[0], 6).unwrap();
        assert!(batch.reset);
        assert_eq!(batch.output, VvcPictureOutput::Immediate);
        if discard {
            assert_eq!(batch.discarded, [0, 1, 2, 3, 4, 5]);
            assert!(batch.before.is_empty());
        } else {
            assert_eq!(batch.before, [0, 1, 2, 3, 4, 5]);
            assert!(batch.discarded.is_empty());
        }
        assert_eq!(
            order.retained_references().collect::<Vec<_>>(),
            [(6, false)]
        );
    }
    // A failed transition cannot surface the previous selection later.
    let mut next = VvcLayeredOutputOrder::from_pending_output(layered.into_pending_output());
    let units = projected(nals(ILRP));
    assert!(next.observe_au(&units[1], &[6, 7]).is_err());
    let restart = next.observe_au(&units[0], &[8, 9]).unwrap();
    assert!(
        restart
            .iter()
            .all(|pu| pu.batch.before.is_empty() && pu.batch.discarded.is_empty())
    );
}

#[test]
fn spatial_b_frames_keep_actual_ilrp_scale_and_source_after_temporal_extraction() {
    let mut order = VvcLayeredOutputOrder::default();
    let aus = projected(nals(SPATIAL));
    assert_eq!(aus.len(), 5);
    let mut scaled = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        let poc = [0, 4, 2, 1, 3][i];
        let ids = au
            .pictures()
            .map(|pu| (pu.layer_id().get(), poc))
            .collect::<Vec<_>>();
        assert_eq!(ids.len(), if i < 2 { 2 } else { 1 });
        for pu in order.observe_au(au, &ids).unwrap() {
            assert_eq!(pu.batch.poc, poc);
            if pu.layer_id == VvcLayerId::BASE {
                assert_eq!(pu.batch.output, VvcPictureOutput::Hidden);
                continue;
            }
            for (list, entries) in pu.batch.references[0].lists.iter().enumerate() {
                for (index, binding) in entries.iter().enumerate() {
                    if matches!(binding.target, VvcReferenceTarget::InterLayer { .. }) {
                        assert_eq!(binding.source.id(), Some((0, poc)));
                        let scale = binding.scale.unwrap();
                        assert!(scale.constraints_active);
                        // 64 / 96 in Q14.
                        assert_eq!((scale.x, scale.y), (10923, 10923));
                        scaled.push((poc, list, index));
                    } else if binding.active {
                        let (layer, source) = binding.source.id().unwrap();
                        assert_eq!(layer, 1);
                        assert_ne!(source, poc);
                    }
                }
            }
        }
    }
    assert_eq!(scaled, [(0, 0, 0), (0, 1, 0), (4, 0, 1), (4, 1, 0)]);
}

#[test]
fn malformed_identity_or_gap_invalidates_the_entire_ols() {
    let aus = projected(nals(GROUPED));
    let mut order = VvcLayeredOutputOrder::default();
    for bad_ids in [&[][..], &[2], &[2, 2], &[0, 3], &[2, 3, 4]] {
        order.observe_au(&aus[0], &[0, 1]).unwrap();
        assert_eq!(order.retained_references().count(), 2);
        assert!(order.observe_au(&aus[1], bad_ids).is_err());
        assert_eq!(order.retained_references().count(), 0);
        assert!(order.observe_au(&aus[2], &[4, 5]).is_err());
    }
    order.observe_au(&aus[0], &[0, 1]).unwrap();
    assert!(order.observe_au(&aus[2], &[4, 5]).is_err());
    assert_eq!(order.retained_references().count(), 0);
    let independent = projected(nals(GROUPED));
    let first = order.observe_au(&independent[0], &[6, 7]).unwrap();
    assert!(
        first
            .iter()
            .all(|p| p.batch.reset && p.batch.before.is_empty())
    );
    assert!(order.observe_au(&aus[1], &[2, 3]).is_err());
}

fn without_pu(data: &[u8], au: usize, layer: u8) -> Vec<Au> {
    let units = nals(data);
    let aus = projected(units.clone());
    let missing = aus[au]
        .pictures()
        .find(|p| p.layer_id().get() == layer)
        .unwrap();
    let skipped = missing
        .units()
        .iter()
        .filter(|(nal, _)| nal.header().nal_unit_type != VvcNaluType::AudNut)
        .map(|(_, source)| *source.original())
        .collect::<Vec<_>>();
    projected(
        units
            .into_iter()
            .enumerate()
            .filter_map(|(i, nal)| (!skipped.contains(&i)).then_some(nal)),
    )
}

#[test]
fn missing_ilrp_does_not_fall_back_to_a_preceding_au_or_generated_picture() {
    let aus = without_pu(ILRP, 1, 0);
    let mut order = VvcLayeredOutputOrder::default();
    order.observe_au(&aus[0], &[0, 1]).unwrap();
    assert_eq!(aus[1].pictures().len(), 1);
    assert!(matches!(
        order.observe_au(&aus[1], &[3]),
        Err(VvcCodecError::InvalidPicture {
            reason: "missing direct reference layer in this AU"
        })
    ));
    assert_eq!(order.retained_references().count(), 0);
    assert!(order.observe_au(&aus[2], &[4, 5]).is_err());
}

#[test]
fn failure_in_the_last_layer_invalidates_preceding_pus_and_future_references() {
    let aus = without_pu(GROUPED, 1, 1);
    let mut order = VvcLayeredOutputOrder::default();
    order.observe_au(&aus[0], &[0, 1]).unwrap();
    order.observe_au(&aus[1], &[2]).unwrap();
    assert_eq!(order.retained_references().count(), 3);
    // The lower PU has both required references. The upper PU lacks
    // its POC 1. It must not bind the lower layer's POC 1 or publish
    // that layer's tentative transition from this AU.
    assert!(matches!(
        order.observe_au(&aus[2], &[4, 5]),
        Err(VvcCodecError::InvalidPicture {
            reason: "missing active reference picture"
        })
    ));
    assert_eq!(order.retained_references().count(), 0);
    let restart = order.observe_au(&aus[0], &[6, 7]).unwrap();
    assert!(
        restart
            .iter()
            .all(|p| p.batch.before.is_empty() && p.batch.discarded.is_empty())
    );
}

fn layer(id: u8) -> VvcLayerId {
    VvcLayerId::try_from(id).unwrap()
}

fn enqueue(dpb: &mut Dpb<u8>, pic: &Picture, id: u8) -> VvcOutputBatch<u8> {
    let mut batch = VvcOutputBatch::new(pic, 1);
    dpb.store(pic, id, &mut batch, Default::default(), Default::default())
        .unwrap();
    batch
}

#[test]
fn a_single_bump_releases_the_entire_minimum_poc_group_in_layer_order() {
    let mut dpb = Dpb::default();
    let mut lower = picture(1);
    lower.limits.capacity = 5;
    lower.limits.reorder = 2;
    let mut upper = lower.clone();
    upper.layer = layer(7);
    assert_eq!(
        enqueue(&mut dpb, &lower, 3).output,
        VvcPictureOutput::Implicit
    );
    assert_eq!(
        enqueue(&mut dpb, &upper, 1).output,
        VvcPictureOutput::Implicit
    );
    let later = Picture { poc: 2, ..lower };
    let batch = enqueue(&mut dpb, &later, 5);
    assert_eq!(batch.before, [3, 1]);
    assert_eq!(batch.output, VvcPictureOutput::Implicit);
    assert!(batch.after.is_empty());
    let same = Picture {
        layer: upper.layer,
        ..later
    };
    let mut last = enqueue(&mut dpb, &same, 2);
    dpb.end_bitstream(same.layer, &mut last).unwrap();
    assert_eq!(last.before, [5]);
    assert_eq!(last.output, VvcPictureOutput::Immediate);
    assert!(last.after.is_empty());
}

#[test]
fn partial_clvss_never_revives_prior_output_as_a_generated_long_term_reference() {
    let mut dpb = Dpb::default();
    let mut lower = picture(1);
    lower.limits.reorder = 2;
    let upper = Picture {
        layer: layer(3),
        ..lower.clone()
    };
    enqueue(&mut dpb, &lower, 0);
    enqueue(&mut dpb, &upper, 1);
    dpb.start_layer(upper.layer).unwrap();
    assert_eq!(dpb.retained_references().collect::<Vec<_>>(), [(0, false)]);
    let mut recovery = Picture {
        poc: 2,
        output: false,
        clvss: true,
        ..upper
    };
    recovery.role = role(VvcNaluType::GdrNut);
    recovery.role.recovery = refresh::Recovery::Recovering;
    let generated = dpb
        .resolve(&recovery, 0, VvcReferenceTarget::LongTerm(1), true, false)
        .unwrap();
    assert_eq!(generated.source, VvcReferenceSource::Generated { poc: 1 });
    dpb.mark(
        &recovery,
        &[references::Mark {
            poc: 1,
            long_term: true,
        }],
    );
    assert_eq!(dpb.retained_references().collect::<Vec<_>>(), [(0, false)]);
    // Capacity is three. The first bump frees the old upper slot but
    // leaves the lower reference and the generated LTRP in the DPB.
    let batch = enqueue(&mut dpb, &recovery, 2);
    assert_eq!(batch.before, [0, 1]);
    assert_eq!(
        dpb.retained_references().collect::<Vec<_>>(),
        [(0, false), (2, false)]
    );
    let resolved = dpb
        .resolve(&recovery, 0, VvcReferenceTarget::LongTerm(1), true, false)
        .unwrap();
    assert_eq!(resolved.source, generated.source);
}

#[test]
fn cvss_flushes_or_discards_all_layers_once_before_restarting_poc() {
    for discard in [false, true] {
        let mut dpb = Dpb::default();
        let mut lower = picture(8);
        lower.limits.reorder = 2;
        let upper = Picture {
            layer: layer(3),
            ..lower.clone()
        };
        enqueue(&mut dpb, &lower, 2);
        enqueue(&mut dpb, &upper, 3);
        let mut batch = VvcOutputBatch::new(&picture(0), 1);
        dpb.start_sequence(discard, &mut batch).unwrap();
        if discard {
            assert_eq!(batch.discarded, [2, 3]);
            assert!(batch.before.is_empty());
        } else {
            assert_eq!(batch.before, [2, 3]);
            assert!(batch.discarded.is_empty());
        }
        assert_eq!(dpb.retained_references().count(), 0);
        enqueue(&mut dpb, &picture(0), 4);
    }
}

#[test]
fn same_layer_uniqueness_outlives_a_partial_clvss() {
    let gdr = assemble(nals(&refresh_fixture::intra_gdr(2)));
    let mut state = None;
    let mut input = Input::single(&gdr[0]);
    let mut limits = picture(0).limits;
    limits.reorder = 0;
    input.order = Order::Layered {
        poc: 0,
        clvss: true,
        output_layer: true,
        first_in_cvs: true,
        limits,
    };
    let first = Sequence::next(&mut state, &input).unwrap();
    state.as_mut().unwrap().commit(&first, &[]).unwrap();
    // An immediate IRAP would be rejected by its ordering constraint
    // first. An overlapping GDR directly exercises the CVS uniqueness set.
    input.order = Order::Layered {
        poc: 0,
        clvss: true,
        output_layer: true,
        first_in_cvs: false,
        limits,
    };
    let duplicate = Sequence::next(&mut state, &input).unwrap();
    assert!(matches!(
        state.as_mut().unwrap().commit(&duplicate, &[]),
        Err(VvcCodecError::InvalidPicture {
            reason: "duplicate picture order count"
        })
    ));
}

fn direct(max_tid_plus1: u8) -> VvcDirectReference {
    VvcDirectReference {
        layer_id: VvcLayerId::BASE,
        max_tid_plus1,
    }
}

#[test]
fn ilrp_requires_a_real_active_lower_layer_within_the_vps_temporal_limit() {
    use VvcNaluType::*;
    let mut current = picture(5);
    current.layer = layer(1);
    current.tid = 2;
    current.clvss = true;
    let mut dpb = Dpb::default();
    let mut prior = picture(5);
    prior.tid = 2;
    let select =
        |dpb: &Dpb<u8>, layer, active| dpb.resolve_inter_layer(&current, 0, layer, active, false);
    assert!(select(&dpb, direct(3), true).is_err());
    enqueue(&mut dpb, &prior, 9);
    assert!(select(&dpb, direct(2), true).is_err());
    assert!(select(&dpb, direct(3), false).is_err());
    let same = VvcDirectReference {
        layer_id: current.layer,
        ..direct(3)
    };
    assert!(select(&dpb, same, true).is_err());
    let (binding, whole) = select(&dpb, direct(3), true).unwrap();
    assert!(whole);
    assert_eq!(binding.source.id(), Some(9));
    assert_eq!(binding.source.poc(), Some(current.poc));
    for (kind, zero, non_ref, tid, valid) in [
        (IdrNLp, false, false, 0, true),
        (CraNut, false, false, 0, true),
        (GdrNut, true, false, 0, true),
        (GdrNut, false, false, 0, false),
        (IdrNLp, false, true, 0, false),
        (TrailNut, false, false, 3, false),
    ] {
        let mut dpb = Dpb::default();
        let slot = Picture {
            role: role(kind),
            non_ref,
            tid,
            gdr_recovery_zero: zero,
            ..prior.clone()
        };
        enqueue(&mut dpb, &slot, 10);
        assert_eq!(
            select(&dpb, direct(if tid > 0 { 4 } else { 0 }), true).is_ok(),
            valid
        );
    }
    let mut generated = Dpb::default();
    prior.poc += 1;
    prior.clvss = true;
    prior.role.recovery = refresh::Recovery::Recovering;
    generated
        .resolve(&prior, 0, VvcReferenceTarget::ShortTerm(5), true, false)
        .unwrap();
    assert!(select(&generated, direct(3), true).is_err());
}

#[test]
fn ilrp_checks_the_full_treated_layout_but_allows_a_whole_lower_picture() {
    use VvcNaluType::*;
    let mut current = subpictures::regions(1, [RadlNut; 2]);
    current.layer = layer(1);
    current.role = role(RadlNut);
    let mut mixed = subpictures::regions(1, [RadlNut, RaslNut]);
    mixed.role.kind = refresh::Kind::MixedRasl;
    let mut dpb = Dpb::default();
    enqueue(&mut dpb, &mixed, 0);
    let (_, whole) = dpb
        .resolve_inter_layer(&current, 0, direct(1), true, false)
        .unwrap();
    assert!(!whole);
    assert!(
        dpb.resolve_inter_layer(&current, 1, direct(1), true, false)
            .is_err()
    );
    for n in 0..4 {
        let mut modified = current.clone();
        let other = &mut modified.subpictures[1].region;
        match n {
            0 => other.id += 1,
            1 => other.extent[0] += 1,
            2 => other.ctu_log2 += 1,
            _ => other.treated_as_picture = false,
        }
        assert!(
            dpb.resolve_inter_layer(&modified, 0, direct(1), true, false)
                .is_err()
        );
    }
    for kind in [RadlNut, RaslNut] {
        let mut dpb = Dpb::default();
        let whole = Picture {
            role: role(kind),
            ..picture(1)
        };
        enqueue(&mut dpb, &whole, 0);
        let result = dpb.resolve_inter_layer(&current, 0, direct(1), true, false);
        if kind == RaslNut {
            assert!(result.is_err());
        } else {
            assert!(result.unwrap().1);
        }
    }
}
