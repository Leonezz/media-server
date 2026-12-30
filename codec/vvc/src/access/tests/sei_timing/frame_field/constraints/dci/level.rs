//! §7.4.3.1. Do not combine one alternative's level with another's
//! profile. Conversely a higher level declaration is not itself proof
//! that the actual OLS exceeds every lower candidate.
use super::*;
use crate::access::tests::constraints::spatial_vps;

fn one(s: &mut [u8]) {
    s[3] = 16;
}

fn multi_one(s: &mut [u8]) {
    multilayer(s);
    one(s);
}

// L3 has enough tiles for both layers. Its area limit is 960 × 576.
fn multi_three(s: &mut [u8]) {
    multilayer(s);
    s[3] = 48;
}

#[test]
fn dci_level_checks_actual_single_layer_shape_as_one_candidate() {
    let large = first(
        include_bytes!("../../../../../../../tests/vtm-large-intra-ibc.vvc"),
        5,
    );
    for (dci, fail) in [
        (capability(&[one]), true),
        (capability(&[one, no_idr]), true),
        (capability(&[one, no_trail]), false),
        // Even the upper bound of reserved code 17 fails. Another
        // complete alternative can still cover this OLS.
        (capability(&[|s| s[3] = 17]), true),
        (capability(&[|s| s[3] = 17, no_trail]), false),
        // Reserved 33 is between 2 and 2.1. This picture fits 2.1.
        (capability(&[|s| s[3] = 33]), false),
        (capability(&[|s| s[3] = 255]), false),
    ] {
        let mut units = large.clone();
        units.insert(0, dci);
        Readers::default().picture(&units, fail.then_some(4));
    }
    // §7.4.4.1 Note 1 is informative. VTM 24 compares the maximum
    // advertised DCI level directly with the SPS. A.4 bounds the actual
    // OLS, so a higher SPS declaration alone cannot prove a violation.
    let mut smaller = sample(|_| {})[..5].to_vec();
    smaller.insert(0, capability(&[one]));
    Readers::default().picture(&smaller, None);
    // A real contradiction with both the old OLS and the capability
    // is attributed to a late DCI, not to an unrelated following VCL.
    let mut readers = Readers::default();
    readers.picture(&large, None);
    readers.picture(&smaller, Some(0));
}

#[test]
fn dci_level_checks_dpb_for_video_but_not_for_still() {
    let mut source = first(
        include_bytes!("../../../../../../../tests/vtm-wpp-tb32-bdpcm-b.vvc"),
        5,
    );
    // 264 × 136 at level one: at most eight buffered pictures.
    source[0] = edited(&source[0], |s| {
        s[3] = 64;
        s[13] |= 0x80;
    });
    for (dci, fail) in [
        (capability(&[one]), true),
        (
            capability(&[one, |s| {
                one(s);
                s[2] = 66 << 1;
            }]),
            false,
        ),
        (capability(&[|s| s[3] = 32]), false),
    ] {
        let mut input = source.clone();
        input.insert(0, dci);
        Readers::default().picture(&input, fail.then_some(4));
    }
}

#[test]
fn dci_level_rejects_high_tier_below_four_only_as_a_candidate() {
    let high = |s: &mut [u8]| {
        s[2] |= 1;
        s[3] = 51;
    };
    for (dci, fail) in [
        (capability(&[high]), true),
        (capability(&[high, one]), false),
    ] {
        let mut units = sample(|_| {})[..5].to_vec();
        units.insert(0, dci);
        // With no valid alternative, the declaration itself proves the violation.
        Readers::default().picture(&units, fail.then_some(0));
    }
}

#[test]
fn a_dci_must_cover_the_tile_total_of_the_same_au() {
    let source = first(
        include_bytes!("../../../../../../../tests/vtm-spatial.vvc"),
        14,
    );
    for (dci, fail) in [
        (capability(&[multi_one, ten_bits]), true),
        (capability(&[multi_one, multilayer]), false),
    ] {
        let mut units = source.clone();
        units.insert(2, dci);
        external_au(&units[3], &units[..9]).unwrap();
        assert_eq!(physical(units.clone()).err(), fail.then_some(13));
        assert_eq!(external_au(&units[3], &units).is_err(), fail);
    }
}

#[test]
fn dci_level_requires_actual_vps_layers_even_with_an_external_selection() {
    let source = first(
        include_bytes!("../../../../../../../tests/vtm-spatial.vvc"),
        14,
    );
    for (width, capacity, candidates, fail) in [
        (960, 8, capability(&[multi_three]), false),
        (960, 12, capability(&[multi_three, ten_bits]), true),
        (968, 8, capability(&[multi_three, ten_bits]), true),
        (968, 8, capability(&[multi_three, multilayer]), false),
    ] {
        let mut units = source.clone();
        units[2] = spatial_vps(&source[2], 51, (width, 576), &[capacity]);
        units.insert(2, candidates);
        // A raw AU with just the base does not establish this
        // multi-layer target. With both PUs the VPS alone suffices.
        external_au(&units[3], &units[..9]).unwrap();
        assert_eq!(physical(units.clone()).err(), fail.then_some(13));
        assert_eq!(external_au(&units[3], &units).is_err(), fail);
    }
}

const DCI_ERROR: &str = "no DCI profile covers all constraints of this OLS";

#[test]
fn dci_level_waits_for_the_actual_sps_dpb_sublayer() {
    use wire_codec::{BitRead, BitWrite, MsbBitWriter, RbspBitReader};
    // VVenC 256 × 128. The original one DPB row starts at bit 107.
    // Signal all six rows and raise capacity to nine at TID 4 or 5.
    let source = first(
        include_bytes!("../../../../../../../tests/vvenc-hdr.vvc"),
        9,
    );
    for threshold in [4, 5] {
        let mut bits = RbspBitReader::new(source[1].payload().as_ref());
        let mut w = MsbBitWriter::new();
        for _ in 0..106 {
            w.write_bit(bits.read_bit().unwrap());
        }
        assert!(!bits.read_bit().unwrap());
        assert_eq!(bits.read_bits(5).unwrap(), 7);
        assert_eq!(bits.read_bits(5).unwrap(), 6);
        assert!(bits.read_bit().unwrap());
        w.write_bit(true);
        for tid in 0..6 {
            w.write_ue(if tid >= threshold { 8 } else { 6 }).unwrap();
            w.write_ue(5).unwrap();
            w.write_ue(0).unwrap();
        }
        // The original row ends at RBSP bit 118. The VUI
        // alignment starts at EBSP byte 159 bit 4 after two EPBs.
        for _ in 118..((159 - 2) * 8 + 4) {
            w.write_bit(bits.read_bit().unwrap());
        }
        assert_eq!(bits.read_bits(4).unwrap(), 0);
        while !w.bits_written().is_multiple_of(8) {
            w.write_bit(false);
        }
        while bits.more_rbsp_data() {
            w.write_bit(bits.read_bit().unwrap());
        }
        w.write_rbsp_trailing_bits();
        let mut units = source.clone();
        units[1] = VvcNalUnit::try_new(source[1].header(), w.into_ebsp_bytes()).unwrap();
        let parse = |n: &VvcNalUnit| {
            VvcSequenceHeader::inspect_bytes(n.payload().clone())
                .parsed
                .unwrap()
        };
        let modified = parse(&units[1]);
        assert_eq!(modified.vui, parse(&source[1]).vui);
        assert_eq!(modified.dpb_parameters.len(), 6);
        // The L4 alternative satisfies VTM 24's numerical check of
        // §7.4.4.1 Note 1, but excludes this CVS's IDR. VTM reconstructs
        // the original five frames in both cases. §7.4.3.1 requires
        // one alternative to cover *all* OLS facts, including the IDR.
        units.insert(1, capability(&[one, no_idr]));
        let mut readers = Readers::default();
        // The general SPS level 2 permits all rows. The level 1 DCI
        // cannot fail on the IDR simply because a higher row is present.
        readers.picture(&units[..6], None);
        readers.picture(&units[6..8], (threshold == 4).then_some(1));
        if threshold == 5 {
            readers.picture(&units[8..], Some(1));
        }
    }
}

#[test]
fn dci_level_uses_only_an_established_multilayer_target() {
    let source = first(
        include_bytes!("../../../../../../../tests/vtm-spatial.vvc"),
        19,
    );
    for (rows, expected) in [([8, 8, 8, 12, 12], None), ([8, 8, 12, 12, 12], Some(1))] {
        let mut initial = source[..14].to_vec();
        initial[2] = spatial_vps(&source[2], 51, (960, 576), &rows);
        initial.insert(2, capability(&[multi_three]));
        check_source_reason(&[(&initial, None), (&source[14..], expected)], DCI_ERROR);
    }
}

#[test]
fn dci_level_late_ols_preserves_matching_area_capacity_pairs() {
    let source = first(
        include_bytes!("../../../../../../../tests/vtm-spatial.vvc"),
        14,
    );
    let stream = |width, capacity| {
        let mut units = source.clone();
        units[2] = spatial_vps(&source[2], 51, (width, 576), &[capacity]);
        units
    };
    let wide = stream(960, 8);
    let mut deep = stream(640, 12);
    deep.insert(2, capability(&[multi_three]));
    // Both CVSs fit L3. A fictitious 960 × 576 with capacity 12 would
    // not, so those maxima must not be multiplied across bindings.
    check_source_reason(&[(&wide, None), (&deep, None)], DCI_ERROR);
    check_source_reason(
        &[(&stream(960, 12), None), (&deep, Some(2)), (&wide, None)],
        DCI_ERROR,
    );
}

#[test]
fn dci_level_grid_requires_a_referenced_pps() {
    let mut units = first(
        include_bytes!("../../../../../../../tests/vtm-subpic-dbf-closed.vvc"),
        6,
    );
    units.insert(0, capability(&[one]));
    physical(units.clone()).unwrap();
    assert!(matches!(
        VvcAccessUnit::try_new(None, units),
        Err(VvcCodecError::InvalidPicture { reason: DCI_ERROR })
    ));
}
