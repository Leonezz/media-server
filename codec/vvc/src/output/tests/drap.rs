//! H.274 §§8.11.2 and 8.24.2. Use the actual active slots of every slice.
use super::*;
use wire_codec::ebsp::rbsp_vec_to_ebsp_bytes;

fn original_nal(signal: VvcOrderSignal) -> usize {
    let VvcOrderSignal::DependentRap(nal) = signal else {
        panic!("{signal:?}")
    };
    nal
}

pub(super) fn prefix(layer: u8, mut body: Vec<u8>) -> VvcNalUnit {
    let mut h = VvcNaluHeader::new(VvcNaluType::PrefixSeiNut);
    h.nuh_layer_id = VvcLayerId::try_from(layer).unwrap();
    body.push(0x80);
    VvcNalUnit::try_new(h, rbsp_vec_to_ebsp_bytes(body)).unwrap()
}

pub(super) fn extended(minus_one: u16, ids: &[u16]) -> Vec<u8> {
    assert!((1..=8).contains(&ids.len()));
    let mut raw = vec![206, 4 + 2 * ids.len() as u8];
    raw.extend(minus_one.to_be_bytes());
    raw.extend([0, ids.len() as u8 - 1]);
    raw.extend(ids.iter().flat_map(|id| id.to_be_bytes()));
    raw
}

// As in reordered(), the following explicit P headers were checked with
// FFmpeg trace_headers. The three final bytes only frame the CABAC data.
fn third(active: bool) -> VvcNalUnit {
    if active {
        // L0 = [2, 1], both active.
        edit(&nals(VTM)[11], |p| p[1] = 0x0e)
    } else {
        // L0 = [2], inactive L1 = [1].
        nal(
            VvcNaluType::TrailNut,
            &[0x94, 0x0e, 0x51, 0x42, 0xd2, 0x89, 0xe0, 0xab, 0xcd, 0x80],
        )
    }
}

fn second() -> VvcNalUnit {
    // P2 active L0 = [0], inactive L1 = [1].
    nal(
        VvcNaluType::TrailNut,
        &[0x94, 0x0a, 0x51, 0x42, 0x55, 0x89, 0xe0, 0xab, 0xcd, 0x80],
    )
}

#[test]
fn following_references_obey_both_decoding_and_output_order() {
    for arrives_first in [true, false] {
        for marker in [
            None,
            Some(vec![145, 0]),
            Some(extended(1, &[0])),
            // An unobserved extra ID cannot turn ordinary POC 1 into a RAP.
            Some(extended(1, &[0, 7])),
        ] {
            for active in [true, false] {
                let mut stream = reordered();
                if arrives_first {
                    stream.truncate(6);
                    stream.push(nals(VTM)[8].clone());
                    stream.push(second());
                }
                // R1 precedes X2 either in both orders or only on output.
                // C3 follows X2 in both. Its active list determines legality.
                if let Some(msg) = &marker {
                    stream.insert(6 + usize::from(arrives_first), prefix(0, msg.clone()));
                }
                stream.push(third(active));
                let pictures = assemble(stream);
                let mut order = VvcOutputOrder::default();
                for (id, au) in pictures[..3].iter().enumerate() {
                    order.observe(au, id).unwrap();
                }
                let last = order.observe_tracked(&pictures[3], 3, |_, _| panic!("no SEI on C3"));
                if marker.is_some() && active {
                    assert!(matches!(
                        last,
                        Err(VvcCodecError::InvalidPicture {
                            reason: "active reference crosses a dependent RAP",
                        })
                    ));
                    assert_eq!(order.retained_references().count(), 0);
                    assert!(order.observe(&pictures[0], 4).unwrap().reset);
                } else {
                    let last = last.unwrap();
                    let r = &last.references[0].lists[usize::from(!active)][usize::from(active)];
                    assert_eq!(r.source.poc(), Some(1));
                    assert_eq!(r.active, active);
                }
            }
        }
    }
}

#[test]
fn following_drap_and_edrap_exceptions_apply_independently() {
    for drap in [false, true] {
        let mut stream = reordered();
        stream.truncate(6);
        stream.push(prefix(0, extended(6, &[0])));
        stream.push(nals(VTM)[8].clone());
        stream.push(edrap_boundary(true, true));
        if drap {
            stream.push(prefix(0, vec![145, 0]));
        }
        stream.extend([second(), third(true)]);
        let pictures = assemble(stream);
        let mut order = VvcOutputOrder::default();
        for (id, picture) in pictures[..3].iter().enumerate() {
            order.observe(picture, id).unwrap();
        }
        // The EDRAP list permits P1. The DRAP exception covers only P0.
        assert_eq!(order.observe(&pictures[3], 3).is_ok(), !drap);
    }
}

#[test]
fn following_only_applies_to_a_real_reference_in_the_same_clvs() {
    let mut stream = reordered();
    stream.pop();
    stream.insert(6, prefix(0, vec![145, 0]));
    let mut order = VvcOutputOrder::default();
    for (id, au) in assemble(stream).iter().enumerate() {
        order.observe(au, id as i32).unwrap();
    }
    // X2 remains queued. Only a real, earlier output on this layer in
    // this CLVS crosses its boundary. Active LTRPs follow the same rule.
    let base = VvcLayerId::BASE;
    for (layer, restart, output, restricted) in [
        (base, false, true, true),
        (VvcLayerId::try_from(1).unwrap(), false, true, false),
        (base, true, true, false),
        (base, false, false, false),
    ] {
        let mut dpb = order.dpb.clone();
        if restart {
            dpb.start_layer(layer).unwrap();
        }
        store(
            &mut dpb,
            Picture {
                layer,
                output,
                ..picture(1)
            },
        )
        .unwrap();
        let next = Picture {
            layer,
            ..picture(3)
        };
        let target = VvcReferenceTarget::LongTerm(1);
        assert!(dpb.resolve(&next, 0, target, false, false).is_ok());
        assert_eq!(
            dpb.resolve(&next, 0, target, true, false).is_err(),
            restricted
        );
    }
}

fn edrap_boundary(leading: bool, referenceable: bool) -> VvcNalUnit {
    let mut msg = extended(8, if referenceable { &[0, 7] } else { &[0] });
    msg[4] |= u8::from(leading) << 7;
    prefix(0, msg)
}

#[test]
fn following_leading_picture_exceptions_use_real_edrap_identities() {
    for leading in [false, true] {
        for referenceable in [false, true] {
            let mut stream = reordered();
            stream.truncate(6);
            stream.push(prefix(0, extended(6, &[0])));
            stream.push(nals(VTM)[8].clone());
            stream.push(edrap_boundary(leading, referenceable));
            // For C2 before X3, only the EDRAP leading condition applies.
            stream.push(prefix(0, vec![145, 0]));
            // X3 uses P0, keeps P1 inactive. C2 uses P1.
            stream.push(nal(
                VvcNaluType::TrailNut,
                &[0x94, 0x0e, 0x51, 0x42, 0x74, 0xa2, 0x78, 0xab, 0xcd, 0x80],
            ));
            stream.push(nal(
                VvcNaluType::TrailNut,
                &[0x94, 0x0a, 0x51, 0x42, 0xe2, 0x78, 0xab, 0xcd, 0x80],
            ));
            let mut order = VvcOutputOrder::default();
            let pictures = assemble(stream);
            for (id, au) in pictures[..3].iter().enumerate() {
                order.observe(au, id).unwrap();
            }
            let last = order.observe(&pictures[3], 3);
            assert_eq!(last.is_ok(), !leading || referenceable, "{last:?}");
            if let Ok(last) = last {
                assert_eq!(last.references[0].lists[0][0].source.id(), Some(1));
            }
        }
    }
}

#[test]
fn following_leading_picture_cannot_output_before_a_predecessor() {
    for (leading, ids) in [
        (false, &[0][..]),
        (true, &[0]),
        (false, &[0, 7]),
        (true, &[0, 7]),
    ] {
        let mut stream = reordered();
        stream.pop();
        stream[1] = edit(&stream[1], |sps| sps[12] = 0xdf); // reorder = 2
        let mut marker = extended(8, ids);
        marker[4] |= u8::from(leading) << 7;
        stream.push(prefix(0, marker));
        // X3 uses P0, C1 uses X3 only. P2 is still awaiting output.
        stream.push(nal(
            VvcNaluType::TrailNut,
            &[0x94, 0x0e, 0x51, 0x42, 0x78, 0x9e, 0xab, 0xcd, 0x80],
        ));
        stream.push(nal(
            VvcNaluType::TrailNut,
            &[0x94, 0x06, 0x51, 0x42, 0x48, 0x9e, 0xab, 0xcd, 0x80],
        ));
        let mut order = VvcOutputOrder::default();
        let pictures = assemble(stream);
        for (id, au) in pictures[..3].iter().enumerate() {
            order.observe(au, id).unwrap();
        }
        let last = order.observe(&pictures[3], 3);
        assert_eq!(last.is_ok(), !leading, "{last:?}");
        if leading {
            assert!(matches!(
                last,
                Err(VvcCodecError::InvalidPicture {
                    reason: "picture precedes an EDRAP predecessor in output order",
                })
            ));
        }
        if let Ok(last) = last {
            assert_eq!(last.references[0].lists[0][0].source.id(), Some(2));
        }
    }
}

#[test]
fn edrap_requires_real_picture_identities_and_unique_ids_per_irap() {
    for (first, second, listed, ok) in [
        (Some(6), u16::MAX, &[0, 7][..], true),
        (Some(6), 6, &[0, 7], false),               // reused RapPicId
        (Some(6), 0, &[0], false),                  // omitted POC 1
        (Some(6), 0, &[0, 1], false),               // POC 1 does not imply RapPicId 1
        (None, 0, &[0, 1], false),                  // ordinary POC 1
        (Some(u16::MAX), 0, &[0, u16::MAX], false), // 65536 cannot wrap
    ] {
        let mut stream = nals(VTM);
        stream.insert(11, prefix(0, extended(second, listed)));
        if let Some(value) = first {
            // Repeating the same message does not create a second identity.
            let msg = extended(value, &[0]);
            stream.insert(8, prefix(0, msg.repeat(2)));
        }
        let pictures = assemble(stream);
        let mut order = VvcOutputOrder::default();
        order.observe(&pictures[0], 0).unwrap();
        order.observe(&pictures[1], 1).unwrap();
        let mut at = None;
        let result = order.observe_tracked(&pictures[2], 2, |id, signal| {
            at = Some((id, original_nal(signal)));
        });
        assert_eq!(
            result.is_ok(),
            ok,
            "{first:?}/{second}/{listed:?}: {result:?}"
        );
        assert_eq!(at, (!ok).then_some((2, 1)));
        order.observe(&pictures[0], 3).unwrap();
        order.observe(&pictures[1], 4).unwrap();
    }
}

#[test]
fn edrap_uses_the_target_layers_history_and_the_carriers_nal_index() {
    for upper_id in [0, 6] {
        let mut stream = nals(include_bytes!("../../../tests/vtm-grouped.vvc"));
        let msg = extended(1, &[0, 1]);
        let mut nested = vec![133, 1 + msg.len() as u8, 0x30];
        nested.extend(msg);
        stream.insert(19, prefix(0, nested));
        stream.insert(16, prefix(1, extended(upper_id, &[0])));
        stream.insert(14, prefix(0, extended(0, &[0])));
        let aus = layered::projected(stream);
        let mut order = VvcLayeredOutputOrder::default();
        order.observe_au(&aus[0], &[0, 1]).unwrap();
        order.observe_au(&aus[1], &[2, 3]).unwrap();
        let mut at = None;
        let seen = order.observe_au_tracked(&aus[2], &[4, 5], |id, signal| {
            at = Some((id, original_nal(signal)));
        });
        assert_eq!(seen.is_ok(), upper_id == 0);
        assert_eq!(at, (upper_id != 0).then_some((5, 1)));
        if upper_id != 0 {
            assert_eq!(order.retained_references().count(), 0);
            order.observe_au(&aus[0], &[6, 7]).unwrap();
            order.observe_au(&aus[1], &[8, 9]).unwrap();
        }
    }
}

#[test]
fn edrap_uses_a_shared_sparse_budget_and_isolates_snapshots() {
    let mut stream = nals(VTM);
    stream.insert(11, prefix(0, extended(u16::MAX, &[0, 1])));
    stream.insert(8, prefix(0, extended(0, &[0])));
    let pictures = assemble(stream);
    let mut order = VvcOutputOrder::default();
    order.observe(&pictures[0], 0).unwrap();
    order.observe(&pictures[1], 1).unwrap();
    let mut snapshot = order.clone();
    order.observe(&pictures[2], 2).unwrap();
    assert_eq!(snapshot.sequence.as_ref().unwrap().edraps.len(), 1);
    snapshot.observe(&pictures[2], 2).unwrap();
    assert_eq!(snapshot.sequence.as_ref().unwrap().edraps.len(), 2);

    let mut state = None;
    let mut dpb = Dpb::default();
    for (id, picture) in pictures.iter().take(3).enumerate() {
        let mut input = Input::single(picture);
        input.other_edraps = usize::from(u16::MAX);
        let result = advance(&mut state, &mut dpb, &input, id, |_| None);
        if id == 2 {
            assert!(matches!(
                result,
                Err(OutputError::Codec(VvcCodecError::Unsupported {
                    feature: "EDRAP history budget"
                }))
            ));
        } else {
            assert!(result.is_ok());
        }
    }
}

#[test]
fn edrap_referenceable_pictures_must_also_cover_their_own_dependencies() {
    // P2's only active reference is P1. IRAP 0 is inactive there,
    // but P1 uses IRAP 0. P3 only uses P2. RAP IDs need not increase.
    for (second, third, failure) in [
        (&[0, 17][..], &[0, 17, 9][..], None),
        (&[17], &[0, 17, 9], Some((2, 1))),
        (&[0, 17], &[0, 9], Some((3, 0))),
    ] {
        let mut stream = nals(include_bytes!("../../../tests/vtm-rpr-tile-ccalf-p.vvc"));
        stream.insert(15, prefix(0, extended(u16::MAX, third)));
        stream.insert(12, prefix(0, extended(8, second)));
        stream.insert(8, prefix(0, extended(16, &[0])));
        let pictures = assemble(stream);
        let mut order = VvcOutputOrder::default();
        let mut at = None;
        for (id, au) in pictures.iter().enumerate() {
            let seen = order.observe_tracked(au, id, |i, signal| {
                at = Some((i, original_nal(signal)));
            });
            if seen.is_err() {
                assert!(at.is_some());
                break;
            }
            if id == 2 {
                let entries = &seen.unwrap().references[0].lists[0];
                assert!(entries[0].active);
                assert_eq!(entries[0].source.id(), Some(1));
                assert!(
                    entries
                        .iter()
                        .any(|e| !e.active && e.source.id() == Some(0))
                );
            }
        }
        assert_eq!(at, failure);
    }
}

#[test]
fn immediate_gdr_is_an_irap_for_the_vsei_association_only() {
    for count in 0..=2 {
        for indication in [vec![145, 0], extended(0, &[0])] {
            let mut stream = nals(&refresh_fixture::intra_gdr(count));
            stream.insert(8, prefix(0, indication));
            let pictures = assemble(stream);
            let mut order = VvcOutputOrder::default();
            assert_eq!(
                pictures[0].picture_header().ph_recovery_poc_cnt,
                Some(count)
            );
            assert!(!pictures[0].is_random_access());
            order.observe(&pictures[0], 0).unwrap();
            let mut at = None;
            let result = order.observe_tracked(&pictures[1], 1, |id, signal| {
                at = Some((id, original_nal(signal)));
            });
            assert_eq!(result.is_ok(), count == 0, "{count}: {result:?}");
            assert_eq!(at, (count != 0).then_some((1, 1)));
            if count == 0 {
                assert_eq!(
                    result.unwrap().references[0].lists[0][0].source.id(),
                    Some(0)
                );
            }
        }
    }
}

#[test]
fn drap_does_not_promote_a_delayed_recovery_gdr_to_an_irap() {
    for indication in [vec![145, 0], extended(0, &[0])] {
        let mut n = nals(include_bytes!("../../../tests/vtm-gdr-p.vvc"));
        n.truncate(8);
        n.insert(7, prefix(0, indication));
        let au = assemble(n);
        let mut order = VvcOutputOrder::default();
        let start = order.observe(&au[0], 10).unwrap();
        assert!(start.reset);
        assert_eq!(start.output, VvcPictureOutput::Hidden);
        let mut at = None;
        assert!(
            order
                .observe_tracked(&au[1], 11, |id, signal| {
                    at = Some((id, original_nal(signal)));
                })
                .is_err()
        );
        assert_eq!(at, Some((11, 1)));
        assert!(order.observe(&au[0], 12).unwrap().reset);
    }
}

#[test]
fn drap_checks_the_associated_irap_and_recovers_only_on_a_new_start() {
    for skip in [0, 4096] {
        let mut raw = [42, 1, 0x55].repeat(skip);
        raw.extend([133, 3, 0x30, 145, 0]);
        let mut stream = nals(VTM);
        stream.insert(11, prefix(0, raw));
        stream.insert(8, prefix(0, vec![145, 0]));
        let pictures = assemble(stream);
        let mut order = VvcOutputOrder::default();
        order.observe(&pictures[0], 0).unwrap();
        let first = order.observe(&pictures[1], 1).unwrap();
        assert_eq!(first.references[0].lists[0][0].source.id(), Some(0));
        let mut at = None;
        // POC 2 has POC 1 and POC 0 active. Only the latter is the IRAP.
        let result = order.observe_tracked(&pictures[2], 2, |id, signal| {
            at = Some((id, original_nal(signal)));
        });
        assert!(result.is_err());
        assert_eq!(at, Some((2, 1)));
        assert_eq!(order.retained_references().count(), 0);
        assert!(order.observe(&pictures[1], 3).is_err());
        order.observe(&pictures[0], 4).unwrap();
        order.observe(&pictures[1], 5).unwrap();
    }
}

#[test]
fn drap_checks_list_one_even_when_list_zero_only_names_the_irap() {
    let mut units = reordered();
    units.insert(units.len() - 1, prefix(0, vec![145, 0]));
    let pictures = assemble(units);
    let mut order = VvcOutputOrder::default();
    order.observe(&pictures[0], 0).unwrap();
    order.observe(&pictures[1], 1).unwrap();
    // B 1 has L0[0] = IDR 0, L1[0] = P 2.
    let mut at = None;
    assert!(
        order
            .observe_tracked(&pictures[2], 2, |id, signal| {
                at = Some((id, original_nal(signal)));
            })
            .is_err()
    );
    assert_eq!(at, Some((2, 0)));
}

#[test]
fn drap_is_layer_local_and_excludes_real_inter_layer_references() {
    for (stream, allowed) in [
        (
            include_bytes!("../../../tests/vtm-ilrp.vvc").as_slice(),
            true,
        ),
        (
            include_bytes!("../../../tests/vtm-grouped.vvc").as_slice(),
            false,
        ),
    ] {
        let mut n = nals(stream);
        n.insert(21, prefix(1, vec![145, 0]));
        let aus = layered::projected(n);
        let mut order = VvcLayeredOutputOrder::default();
        order.observe_au(&aus[0], &[0, 1]).unwrap();
        order.observe_au(&aus[1], &[2, 3]).unwrap();
        let mut at = None;
        let seen = order.observe_au_tracked(&aus[2], &[4, 5], |id, signal| {
            at = Some((id, original_nal(signal)));
        });
        assert_eq!(seen.is_ok(), allowed);
        if allowed {
            assert_eq!(at, None);
            let lists = &seen.unwrap()[1].batch.references[0].lists;
            for list in lists {
                assert_eq!(list[0].source.id(), Some(4));
                assert!(list[0].active);
            }
        } else {
            assert_eq!(at, Some((5, 3)));
            assert_eq!(order.retained_references().count(), 0);
        }
    }
}
