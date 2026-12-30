use super::*;
use crate::VvcNaluType::*;
use refresh::{Kind, Recovery, Region, Subpicture};

#[path = "../../../tests/support/subpictures.rs"]
mod fixture;
use fixture::{pair, sps};

#[test]
fn gdr_retains_only_the_preceding_irap_evidence_of_its_own_clvs() {
    let mut stream = vec![sps(false)];
    stream.extend(pair(&[0x88, 0x01, 0x80], [IdrNLp; 2]));
    stream.extend(pair(&[0x10, 0x13], [TrailNut; 2]));
    stream.extend(pair(&[0xa8, 0x28, 0x58, 0xc0], [GdrNut; 2]));
    stream.extend(pair(&[0xa8, 0x30, 0x70, 0xc0], [GdrNut; 2]));
    stream.insert(7, super::drap::prefix(0, super::drap::extended(0, &[0])));
    let pictures = assemble(stream);
    for first in [0, 2] {
        let mut order = VvcOutputOrder::default();
        for (id, au) in pictures.iter().enumerate().skip(first) {
            order.observe(au, id).unwrap();
            let state = order.sequence.as_ref().unwrap();
            if id >= 2 {
                assert_eq!(state.associated_irap(), None);
                assert_eq!(state.previous_irap(None), (first == 0).then_some(0));
                assert_eq!(state.edraps.len(), 0);
            } else if id == 1 {
                assert_eq!(state.edraps.len(), 1);
            }
        }
    }
}

#[test]
fn local_edraps_do_not_register_whole_picture_identities() {
    use super::drap::{extended, prefix};
    let mut stream = vec![sps(false)];
    stream.extend(pair(&[0x88, 0x01, 0x80], [IdrNLp; 2]));
    stream.extend(pair(&[0x10, 0x13], [TrailNut; 2]));
    stream.extend(pair(&[0x10, 0x23], [TrailNut; 2]));
    let msg = extended(6, &[0]);
    stream.insert(11, prefix(0, msg.clone()));
    for id in [3, 1] {
        let mut nested = vec![133, 2 + msg.len() as u8, 0x5a, (id << 6) | 0x20];
        nested.extend_from_slice(&msg);
        stream.insert(7, prefix(0, nested));
    }
    let pictures = assemble(stream);
    let local = pictures[1].coded_picture().dependent_raps();
    assert_eq!(local.len(), 2);
    for (i, binding) in local.iter().enumerate() {
        assert_eq!(binding.region, Some(i));
        assert_eq!(binding.slices, i..i + 1);
        assert_eq!(binding.extended.unwrap().0, 3 - i);
    }
    let mut order = VvcOutputOrder::default();
    for (id, au) in pictures.iter().enumerate() {
        order.observe(au, id).unwrap();
        assert_eq!(
            order.sequence.as_ref().unwrap().edraps.len(),
            usize::from(id == 2)
        );
    }
}

#[test]
fn a_partial_idr_has_no_picture_reset_and_cannot_start_the_sequence() {
    let mut stream = vec![sps(false)];
    stream.extend(pair(&[0x88, 0x01, 0x80], [IdrNLp; 2]));
    stream.extend(pair(&[0x10, 0x13], [IdrNLp, TrailNut]));
    stream.extend(pair(&[0x10, 0x23], [TrailNut, IdrNLp]));
    let pictures = assemble(stream);
    assert_eq!(pictures.len(), 3);
    let mut order = VvcOutputOrder::default();
    assert!(matches!(
        order.observe(&pictures[1], 1),
        Err(VvcCodecError::InvalidPicture {
            reason: "missing initial IRAP or GDR picture"
        })
    ));
    for (i, au) in pictures.iter().enumerate() {
        assert_eq!(au.slices()[0].sh_subpic_id, Some(3));
        assert_eq!(au.slices()[1].sh_subpic_id, Some(1));
        let batch = order.observe(au, i).unwrap();
        assert_eq!(batch.reset, i == 0);
        assert_eq!(batch.poc, i as i32);
        assert_eq!(batch.output, VvcPictureOutput::Immediate);
        assert_eq!(batch.references.len(), 2);
    }
}

#[test]
fn mixed_rasl_is_suppressed_at_a_cold_cra_even_if_its_first_slice_is_radl() {
    let mut stream = vec![sps(true)];
    stream.extend(pair(&[0x88, 0x21, 0x80], [CraNut; 2])); // POC 4
    stream.insert(2, nal(PrefixSeiNut, &[207, 0, 0x80]));
    stream.extend(pair(&[0x10, 0x23], [RadlNut, RaslNut]));
    stream.extend(pair(&[0x10, 0x33], [RadlNut; 2]));
    stream.push(nal(EobNut, &[]));
    let pictures = assemble(stream);
    assert_eq!(
        pictures
            .iter()
            .map(|p| p.coded_picture().constrained_rasl())
            .collect::<Vec<_>>(),
        [false, true, false]
    );
    let mut order = VvcOutputOrder::default();
    let cra = order.observe(&pictures[0], 0).unwrap();
    assert_eq!(cra.poc, 4);
    assert_eq!(cra.output, VvcPictureOutput::Implicit);
    let rasl = order.observe(&pictures[1], 1).unwrap();
    assert!(rasl.skipped_rasl);
    assert_eq!(rasl.output, VvcPictureOutput::Hidden);
    assert!(rasl.before.is_empty() && rasl.after.is_empty());
    let radl = order.observe(&pictures[2], 2).unwrap();
    assert_eq!(radl.poc, 3);
    assert_eq!(radl.output, VvcPictureOutput::Immediate);
    assert_eq!(radl.after, [0]);
}

#[test]
fn gdr_suppresses_recovering_pictures_until_the_exact_or_next_greater_poc() {
    for (last, expected) in [(&[0x10, 0x23][..], 2), (&[0x10, 0x33], 3)] {
        let mut stream = vec![sps(false)];
        stream.extend(pair(&[0xa8, 0x03, 0x30], [GdrNut; 2]));
        stream.extend(pair(&[0x10, 0x13], [TrailNut; 2]));
        stream.extend(pair(last, [TrailNut; 2]));
        let pictures = assemble(stream);
        assert_eq!(pictures[0].picture_header().ph_recovery_poc_cnt, Some(2));
        let mut order = VvcOutputOrder::default();
        for (id, au) in pictures.iter().enumerate() {
            let batch = order.observe(au, id).unwrap();
            if id < 2 {
                assert_eq!(batch.output, VvcPictureOutput::Hidden);
            } else {
                assert_eq!(batch.poc, expected);
                assert_eq!(batch.output, VvcPictureOutput::Immediate);
            }
            assert!(batch.before.is_empty() && batch.after.is_empty());
        }
    }
}

// POCs and overlapping recovery points from H.266.1 V3 GDR_D. These
// two-region PH controls have no inter prediction or entropy dependency.
fn overlapping_gdr(reorder: bool) -> Vec<VvcNalUnit> {
    let mut stream = vec![sps(reorder)];
    stream.extend(pair(&[0xa8, 0x28, 0x58, 0xc0], [GdrNut; 2])); // 5 -> 26
    stream.extend(pair(&[0xa8, 0x30, 0x70, 0xc0], [GdrNut; 2])); // 6 -> 33
    stream.extend(pair(&[0x11, 0x93], [TrailNut; 2])); // 25
    stream.extend(pair(&[0x11, 0xa3], [TrailNut; 2])); // 26
    stream.extend(pair(&[0xa8, 0xf0, 0x58, 0xc0], [GdrNut; 2])); // 30 -> 51
    stream
}

#[test]
fn a_third_gdr_cannot_erase_an_earlier_recovery_order_constraint() {
    for (next, last, valid) in [
        (&[0x12, 0x13], &[0x12, 0x23], true),  // 33, 34
        (&[0x12, 0x23], &[0x12, 0x33], true),  // 34, 35, no exact 33
        (&[0x12, 0x23], &[0x12, 0x03], true),  // 34, 32, still below 33
        (&[0x12, 0x23], &[0x12, 0x13], false), // 34, 33
        (&[0x12, 0x33], &[0x12, 0x23], false), // 35, 34, no exact 33
    ] {
        let mut stream = overlapping_gdr(true);
        stream.extend(pair(next, [TrailNut; 2]));
        stream.extend(pair(last, [TrailNut; 2]));
        stream.extend(pair(&[0x13, 0x33], [TrailNut; 2])); // 51
        let units = assemble(stream);
        assert_eq!(units.len(), 8);
        let mut order = VvcOutputOrder::default();
        for (i, au) in units.iter().enumerate() {
            let result = order.observe(au, i);
            if !valid && i == 6 {
                assert!(matches!(
                    result,
                    Err(VvcCodecError::InvalidPicture {
                        reason: "invalid GDR recovery picture order"
                    })
                ));
                assert!(order.retained_references().next().is_none());
                break;
            }
            let batch = result.unwrap();
            assert_eq!(batch.output == VvcPictureOutput::Hidden, batch.poc < 26);
        }
    }
}

#[test]
fn overlapping_gdr_periods_do_not_change_the_first_recovery_boundary() {
    let mut stream = overlapping_gdr(false);
    stream.extend(pair(&[0x12, 0x13], [TrailNut; 2])); // 33
    stream.extend(pair(&[0x13, 0x33], [TrailNut; 2])); // 51
    let pictures = assemble(stream);
    let mut order = VvcOutputOrder::default();
    assert_eq!(pictures.len(), 7);
    for (id, au) in pictures.iter().enumerate() {
        let batch = order.observe(au, id).unwrap();
        assert_eq!(batch.poc, [5, 6, 25, 26, 30, 33, 51][id]);
        assert_eq!(batch.reset, id == 0);
        assert_eq!(batch.output == VvcPictureOutput::Hidden, batch.poc < 26);
    }
}

pub(super) fn regions(poc: i32, kinds: [VvcNaluType; 2]) -> Picture {
    let mut current = picture(poc);
    current.subpictures = kinds
        .into_iter()
        .zip([3, 1])
        .map(|(kind, id)| Subpicture {
            region: Region {
                id,
                treated_as_picture: true,
                ctu_log2: 5,
                extent: [u32::from(id == 1), 0, 0, 0],
            },
            role: role(kind),
        })
        .collect();
    if kinds[0] != kinds[1] {
        current.role.kind = Kind::Mixed;
    }
    current
}

#[test]
fn active_references_match_the_treated_subpicture_id_and_coded_dimensions() {
    let mut dpb = Dpb::default();
    store(&mut dpb, regions(0, [TrailNut; 2])).unwrap();
    let target = VvcReferenceTarget::ShortTerm(0);
    let mut current = regions(1, [TrailNut; 2]);
    current.subpictures[1].region.id = 2;
    assert!(dpb.resolve(&current, 0, target, true, false).is_ok());
    assert!(dpb.resolve(&current, 1, target, true, false).is_err());
    assert!(dpb.resolve(&current, 1, target, false, false).is_ok());
    current.subpictures[1].region.treated_as_picture = false;
    assert!(dpb.resolve(&current, 1, target, true, false).is_ok());
    current.geometry = cropped_geometry();
    assert!(dpb.resolve(&current, 0, target, true, false).is_err());
}

#[test]
fn only_a_collocated_radl_region_can_be_used_from_a_mixed_rasl_picture() {
    let mut dpb = Dpb::default();
    let mut mixed = regions(2, [RadlNut, RaslNut]);
    mixed.role.kind = Kind::MixedRasl;
    mixed.role.recovery = Recovery::SkippedRasl;
    mixed.output = false;
    store(&mut dpb, mixed).unwrap();
    let mut radl = regions(3, [RadlNut; 2]);
    radl.role = role(RadlNut);
    let target = VvcReferenceTarget::ShortTerm(2);
    assert_eq!(
        dpb.resolve(&radl, 0, target, true, false)
            .unwrap()
            .source
            .id(),
        Some(2)
    );
    assert!(dpb.resolve(&radl, 1, target, true, false).is_err());
}

#[test]
fn a_local_stsa_or_irap_does_not_invalidate_the_other_region() {
    for kind in [StsaNut, CraNut] {
        let mut dpb = Dpb::default();
        let mut prior = regions(0, [TrailNut; 2]);
        prior.tid = u8::from(kind == StsaNut);
        let mut current = regions(1, [kind, TrailNut]);
        let mut later = regions(2, [TrailNut; 2]);
        current.tid = prior.tid;
        later.tid = prior.tid;
        store(&mut dpb, prior).unwrap();
        dpb.mark(
            &current,
            &[references::Mark {
                poc: 0,
                long_term: false,
            }],
        );
        let target = VvcReferenceTarget::ShortTerm(0);
        assert!(dpb.resolve(&later, 0, target, true, false).is_err());
        assert_eq!(
            dpb.resolve(&later, 1, target, true, false)
                .unwrap()
                .source
                .id(),
            Some(0)
        );
    }
}
