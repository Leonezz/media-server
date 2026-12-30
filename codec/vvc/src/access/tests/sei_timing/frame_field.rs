//! H.266 §7.4.3.4 and D.12.6. Keep the original VTM slices.
use super::{
    buffering::{DU, Readers},
    *,
};

mod constraints;

fn with_scan(scan: u8) -> Vec<VvcNalUnit> {
    let mut units = vtm()[..7].to_vec();
    units[1] = VvcNalUnit::try_new(
        units[1].header(),
        sequence::with_vui(&units[1], 897, &[scan << 6]),
    )
    .unwrap();
    units
}

fn first_vcl(units: &[VvcNalUnit]) -> usize {
    units
        .iter()
        .position(|n| n.header().nal_unit_type.is_vcl())
        .unwrap()
}

#[test]
fn frame_field_info_is_required_for_field_sequences() {
    let mut field = first(DU, 10);
    field[0] = super::field_sps(&field[0]);
    let mut readers = Readers::default();
    readers.picture(&field, Some(first_vcl(&field)));
    field.insert(4, prefix(0, vec![168, 2, 0, 0x24]));
    readers.picture(&field, Some(4));
    field[4] = prefix(0, vec![168, 1, 0x92]);
    readers.picture(&field, None);
    // FFI is required again on the next picture, even with the same SPS.
    let mut p = first(DU, 17).split_off(10);
    readers.picture(&p, Some(first_vcl(&p)));
    readers.picture(&field, None);
    p.insert(1, prefix(0, vec![168, 1, 0xd2]));
    readers.picture(&p, None);
}

#[test]
fn frame_field_info_is_required_for_mixed_scan() {
    let mut units = with_scan(3);
    let mut readers = Readers::default();
    readers.picture(&units, Some(first_vcl(&units)));
    // A damaged prefix and a reserved suffix with type 168 cannot supply it.
    units.insert(5, prefix(0, vec![168, 1, 0]));
    readers.picture(&units, Some(first_vcl(&units)));
    units.remove(5);
    units.push(nal(VvcNaluType::SuffixSeiNut, &[168, 2, 0, 0x24, 0x80]));
    readers.picture(&units, Some(first_vcl(&units)));
}

#[test]
fn frame_field_info_is_bound_to_the_referenced_sps() {
    let mut units = vtm()[..7].to_vec();
    units.insert(5, prefix(0, vec![168, 1, 0x92]));
    Readers::default().picture(&units, Some(5));
}

#[test]
fn frame_field_info_uses_signalled_source_scan() {
    // 00, 01, 10 and 11 are the two leading VUI flags in syntax order.
    for (flags, expected) in [(0, Some(2)), (1, Some(0)), (2, Some(1)), (3, None)] {
        for scan in 0u8..4 {
            let mut units = with_scan(flags);
            units.insert(5, prefix(0, vec![168, 2, 0, scan << 4 | 4]));
            let wrong = expected.is_some_and(|v| v != scan.min(2));
            Readers::default().picture(&units, wrong.then_some(5));
        }
    }
    // Absent VUI permits an externally supplied scan type (D.11).
    let mut units = first(DU, 10);
    units.insert(4, prefix(0, vec![168, 2, 0, 4]));
    Readers::default().picture(&units, None);
}

#[test]
fn frame_field_info_rejects_an_invalid_number_of_alternating_fields() {
    for minus_one in 0u8..4 {
        let mut units = with_scan(0);
        units.insert(5, prefix(0, vec![168, 2, 0x40, minus_one << 5 | 0x12]));
        Readers::default().picture(&units, (!matches!(minus_one, 1 | 2)).then_some(5));
    }
}

#[test]
fn frame_field_info_checks_nested_and_omitted_targets_before_projection() {
    for skip in [0, 4096] {
        let mut raw = [42, 1, 0x55].repeat(skip);
        // D.6.2: an ID list still covers a layer with just one subpicture.
        raw.extend([133, 5, 0x7e, 168, 2, 0, 0x24]);
        let mut units = with_scan(3);
        units.insert(5, prefix(0, raw.clone()));
        Readers::default().picture(&units, None);
        let mut units = with_scan(2);
        units.insert(5, prefix(0, raw));
        Readers::default().picture(&units, Some(5));
        let mut units = first(GROUPED, 13);
        let mut raw = [42, 1, 0x55].repeat(skip);
        raw.extend([133, 4, 0x18, 168, 1, 0x92]);
        units.insert(11, prefix(1, raw));
        assert_eq!(physical(units).err(), Some(11));
    }
}

#[test]
fn frame_field_info_checks_the_other_pus_sps_only_when_selected_by_nesting() {
    let mut units = first(SEPARATE, 15);
    // The explicit VPS inserts one extra SPS bit (see linked_sps).
    let upper = |flags| {
        VvcNalUnit::try_new(
            units[9].header(),
            sequence::with_vui(&units[9], 898, &[flags]),
        )
        .unwrap()
    };
    let progressive = upper(0x80);
    let mixed = upper(0xc0);
    units[9] = progressive;
    // The source layer 0 has no VUI. Only the other PU requires scan 1.
    units.insert(7, prefix(0, vec![133, 5, 0x18, 168, 2, 0, 0x24]));
    assert!(physical(units.clone()).is_ok());
    units[7] = prefix(0, vec![133, 5, 0x30, 168, 2, 0, 0x24]);
    assert_eq!(physical(units.clone()).err(), Some(7));
    units[10] = mixed;
    assert!(physical(units.clone()).is_ok());
    units[7] = prefix(0, vec![168, 2, 0, 0x24]);
    assert_eq!(physical(units).err(), Some(14));
}

#[test]
fn frame_field_info_survives_c6_promotion_to_a_single_layer() {
    let mut units = first(GROUPED, 13);
    units.insert(6, prefix(0, vec![133, 5, 0x18, 168, 2, 0, 0x24]));
    let source = physical(units.clone()).unwrap();
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let plan = survey
        .select(
            &source,
            Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
            None,
        )
        .unwrap();
    let mut reader = VvcAccessUnitAssembler::default();
    for (n, t) in plan.extract_au(source.into_units()).unwrap() {
        assert!(reader.push(n, t).unwrap().is_none());
    }
    let au = reader.finish().unwrap().unwrap();
    assert!(au.units().iter().any(|(nal,t)| *nal == prefix(0, vec![168, 2, 0, 0x24]) && matches!(t, VvcExtractionSource::Promoted(6, origins) if origins.original_byte(2) == Some(5))));
}

fn display(periods_minus1: u8) -> VvcNalUnit {
    prefix(
        0,
        vec![168, 2, periods_minus1 >> 2, periods_minus1 << 6 | 0x24],
    )
}

#[test]
fn frame_field_variable_rate_rejects_repeated_whole_frames() {
    let mut units = vtm()[..7].to_vec();
    units[1] = with_timing(&units[1], 1, 25, &[0x80, 0x09, 0xc2]);
    units.insert(5, display(0));
    Readers::default().picture(&units, None);
    units[5] = display(1);
    Readers::default().picture(&units, Some(5));
    units[5] = prefix(0, vec![168, 2, 0x40, 0x32]);
    Readers::default().picture(&units, None);
}

#[test]
fn frame_field_minimum_uses_bound_pt_in_either_order() {
    for index in [2, 4] {
        let mut units = first(DU, 10);
        units.insert(index, display(1));
        Readers::default().picture(&units, Some(index));
        // An unbound PT is preserved without assuming a period.
        units.remove(if index == 2 { 3 } else { 2 });
        Readers::default().picture(&units, None);
    }
}

#[test]
fn frame_field_multiple_and_output_minimum_use_distinct_constraints() {
    let mut units = first(DU, 10);
    units[3] = prefix(0, vec![1, 4, 0, 0, 0, 0x60]); // two periods
    units.insert(4, display(1));
    Readers::default().picture(&units, None);
    units[4] = display(2);
    Readers::default().picture(&units, Some(4));
    units[4] = display(3);
    Readers::default().picture(&units, Some(4));
    // Both minus-one syntax elements are eight bits. The period itself
    // can be 256, including beyond the per-NAL optional detail limit.
    units[3] = prefix(0, vec![1, 4, 0, 0, 0x3f, 0xe0]);
    let mut body = [42, 1, 0x55].repeat(4096);
    body.extend([168, 2, 0x3f, 0xe4].repeat(4));
    units[4] = prefix(0, body.clone());
    Readers::default().picture(&units, None);
    let mut short = units.clone();
    short[3] = prefix(0, vec![1, 4, 0, 0, 0x3f, 0xa0]);
    Readers::default().picture(&short, Some(4));
    body.extend([168, 2, 0x3f, 0xe4]);
    units[4] = prefix(0, body);
    // D.2.2 rejects the fifth copy as soon as its NAL is read.
    assert_eq!(physical(units.clone()).err(), Some(4));
    assert!(VvcAccessUnit::try_new(None, units).is_err());
}

// Add one temporal sublayer to the original VTM SPS. The PTL and DPB
// flags start at payload bits 40 and 95. The timing flag is at 879.
fn rates(fixed: [bool; 2]) -> VvcNalUnit {
    use wire_codec::{BitWrite, MsbBitWriter};
    let input = vtm();
    let sps = &input[1];
    let data = sps.payload();
    let mut b = MsbBitWriter::new();
    for bit in 0..880 {
        if bit == 40 {
            b.write_bits(8, 0).unwrap();
        } // no sublayer level
        if bit == 95 {
            b.write_bit(false);
        } // only the highest DPB
        b.write_bit(matches!(bit, 10 | 879) || data[bit / 8] & (0x80 >> (bit % 8)) != 0);
    }
    b.write_bits(32, 1).unwrap();
    b.write_bits(32, 25).unwrap();
    b.write_bits(3, 1).unwrap(); // no NAL/VCL CPB, all sublayer rates
    for rate in fixed {
        // fixed + ue(0) duration, or two explicit variable-rate flags
        b.write_bit(rate);
        b.write_bit(rate);
    }
    b.write_bits(3, 0).unwrap(); // frames, no VUI, no extension
    b.write_rbsp_trailing_bits();
    VvcNalUnit::try_new(sps.header(), b.into_ebsp_bytes()).unwrap()
}

#[test]
fn frame_field_rate_depends_on_selected_htid_not_picture_tid() {
    for fixed in [[false, true], [true, false]] {
        let mut units = vtm()[..7].to_vec();
        units[1] = rates(fixed);
        units.insert(5, display(1));
        // Both schedules remain possible before OLS/Htid selection.
        assert!(physical(units.clone()).is_ok());
        for tid in 0..=1 {
            let point = VvcOperatingPoint::try_new(0, tid).unwrap();
            let mut reader = VvcAccessUnitAssembler::default().with_operating_point(point);
            for (i, n) in units.iter().enumerate() {
                assert!(reader.push(n.clone(), i).unwrap().is_none());
            }
            let mut at = None;
            let result = reader.finish_tracked(|&i| at = Some(i), Err, |_| {});
            assert_eq!(
                result.is_ok(),
                fixed[usize::from(tid)],
                "{tid}: {:?}",
                result.err()
            );
            if result.is_err() {
                assert_eq!(at, Some(5));
            }
        }
        // The inferred default selects the SPS maximum, an initial
        // OPI with htid_plus1 = 1 selects the base sublayer instead.
        assert_eq!(
            VvcAccessUnit::try_new(None, units.clone()).is_ok(),
            fixed[1]
        );
        units.insert(1, nal(VvcNaluType::OpiNut, &[0x4a]));
        assert_eq!(VvcAccessUnit::try_new(None, units).is_ok(), fixed[0]);
    }
}

#[test]
fn frame_field_grouped_ols_uses_the_vps_and_minimum_among_outputs() {
    for (base, upper, reject) in [(0u8, 1, None), (1, 0, None), (1, 2, Some(8))] {
        let (mut units, bp) = buffering::grouped_schedule();
        // OLS 1 of this VTM stream outputs both independent layers.
        units.insert(11, prefix(1, vec![168, 2, 0, upper << 6 | 0x24]));
        units.insert(6, bp);
        units.insert(7, prefix(0, vec![1, 4, 0, 0, 0, 0x20]));
        units.insert(8, display(base));
        let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
        let source = physical(units).unwrap();
        let VvcOlsSelection::Layered(plan) = survey
            .select_ols(
                &source,
                Some(VvcOperatingPoint::try_new(1, 0).unwrap()),
                None,
            )
            .unwrap()
        else {
            panic!()
        };
        let mut reader = plan.assembler().unwrap();
        for (n, t) in plan.extract_au(source).unwrap() {
            assert!(reader.push(n, t).unwrap().is_none());
        }
        let mut at = None;
        let result = reader.finish_tracked(|tag| at = Some(*tag.original()));
        assert_eq!(result.is_err(), reject.is_some(), "{:?}", result.err());
        if reject.is_some() {
            assert_eq!(at, reject);
        }
    }
}
