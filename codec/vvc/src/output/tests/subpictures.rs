use super::*;
use crate::VvcNaluType::*;
use refresh::{Kind, Recovery, Subpicture};

// VTM SPS with two 2x1-CTU regions, explicit IDs 3 and 1. Subpicture
// IDs are intentionally not in index order. Each slice spans two tiles.
// These framing vectors use synthetic entropy bytes, as in the SH tests.
fn sps(reorder: bool) -> VvcNalUnit {
    let mut data = nals(VTM)[1].payload().to_vec();
    data[1] = 0x0b; // 64-sample CTUs
    data[6] |= 0x80; // enable GDR
    data[18] &= 0xef;
    if reorder {
        data[12] = 0xd7; // capacity 3, reorder 1
    }
    data[10] |= 0x80;
    data.splice(10..10, [0xae, 0x5e]); // subpicture layout at RBSP bit 80
    VvcNalUnit::try_new(VvcNaluHeader::new(SpsNut), data.into()).unwrap()
}

fn pair(ph: &'static [u8], kinds: [VvcNaluType; 2]) -> [VvcNalUnit; 4] {
    let mut pps = [0, 0, 0x20, 0x40, 0xc2, 0x07, 0xd9, 0x84, 0, 0x80];
    if kinds[0] != kinds[1] {
        pps[1] |= 0x20;
    }
    let slice = |i: usize| {
        let kind = kinds[i];
        let [prefix, controls] = match kind {
            IdrNLp | IdrWRadl => [0x24, 0xf0],
            CraNut | GdrNut => [0x23, 0x9e],
            _ => [0x27, 0x3c],
        };
        let id_bits = if i == 0 { 0x40 } else { 0 };
        let data = [prefix | id_bits, controls, 0xab, 0xcd, 0xef, 0x80];
        VvcNalUnit::try_new(VvcNaluHeader::new(kind), Bytes::copy_from_slice(&data)).unwrap()
    };
    [
        VvcNalUnit::try_new(VvcNaluHeader::new(PpsNut), Bytes::copy_from_slice(&pps)).unwrap(),
        nal(PhNut, ph),
        slice(0),
        slice(1),
    ]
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
    stream.extend(pair(&[0x10, 0x23], [RadlNut, RaslNut]));
    stream.extend(pair(&[0x10, 0x33], [RadlNut; 2]));
    stream.push(nal(EobNut, &[]));
    let pictures = assemble(stream);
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

fn regions(poc: i32, kinds: [VvcNaluType; 2]) -> Picture {
    let mut current = picture(poc);
    current.subpictures = kinds
        .into_iter()
        .zip([3, 1])
        .map(|(kind, id)| Subpicture {
            id,
            treated_as_picture: true,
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
    current.subpictures[1].id = 2;
    assert!(dpb.resolve(&current, 0, target, true, false).is_ok());
    assert!(dpb.resolve(&current, 1, target, true, false).is_err());
    assert!(dpb.resolve(&current, 1, target, false, false).is_ok());
    current.subpictures[1].treated_as_picture = false;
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
