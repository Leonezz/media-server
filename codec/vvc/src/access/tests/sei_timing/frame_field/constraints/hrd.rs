//! Annex A.4. The conformance points test schedules, not an observed
//! bitrate or a CPB removal clock inferred from the frame rate.
use super::*;
use crate::access::tests::constraints::external_au;
use wire_codec::{BitWrite, MsbBitWriter};

const VCL_RATE: &str = "VCL HRD BitRate exceeds BrVclFactor * MaxBR";
const NAL_RATE: &str = "NAL HRD BitRate exceeds BrNalFactor * MaxBR";
const VCL_SIZE: &str = "VCL HRD CpbSize exceeds CpbVclFactor * MaxCPB";
const NAL_SIZE: &str = "NAL HRD CpbSize exceeds CpbNalFactor * MaxCPB";

fn check(units: &[VvcNalUnit], reason: Option<&str>) {
    assert_eq!(
        physical(units.to_vec()).err(),
        reason.map(|_| first_vcl(units))
    );
    let result = VvcAccessUnit::try_new(None, units.to_vec());
    if let Some(expected) = reason {
        assert!(
            matches!(&result, Err(VvcCodecError::InvalidPicture { reason }) if *reason == expected),
            "{:?}",
            result.err()
        );
    } else {
        result.unwrap();
    }
}

#[test]
fn vcl_ceilings_are_independent_of_the_nal_transport_schedule() {
    // VTM 24.0 Main 10, level 4. Keep the APS, VCL and DPH, with
    // BP, PT and DUI external. Only the three SPS scales change.
    let mut units = first(DU, 10);
    units.retain(|n| n.header().nal_unit_type != VvcNaluType::PrefixSeiNut);
    let original = units[0].clone();
    for (rate, size, du, reason) in [
        (1, 3, 6, None),
        (5, 7, 7, None),           // each maximum is 6.4 M
        (6, 3, 6, Some(VCL_RATE)), // 12.8 M, above 12 M but below 13.2 M
        (1, 8, 6, Some(VCL_SIZE)),
        (1, 3, 8, Some(VCL_SIZE)),
    ] {
        units[0] = edited(&original, |s| {
            assert_eq!(&s[119..121], &[0x21, 0x36]);
            s[119] = 0x20 | rate;
            s[120] = (size << 4) | du;
        });
        let bytes = units[0].payload().clone();
        let report = VvcSequenceHeader::inspect_bytes(bytes.clone());
        assert_eq!(
            report.parsed.as_ref().unwrap(),
            &VvcSequenceHeader::decode_wire(&mut ByteReader::from_bytes(bytes.clone())).unwrap()
        );
        for (name, pos) in [
            ("bit_rate_scale", BitPos::new(119, 4)),
            ("cpb_size_scale", BitPos::new(120, 0)),
            ("cpb_size_du_scale", BitPos::new(120, 4)),
        ] {
            let field = report
                .tree
                .find_by_path(&format!(
                    "rbsp.sps_timing_hrd.general_timing_hrd_parameters.{name}"
                ))
                .unwrap();
            assert_eq!(field.span.start, pos);
            assert_eq!(report.tree.node_at_bit(pos), BitHit::Node(field.id));
        }
        assert_coverage(&report.tree, bytes.len());
        let limits = report.parsed.unwrap().nal_hrd_limits(0).unwrap();
        assert_eq!(limits.max_bit_rate(), 13_200_000);
        check(&units, reason);
    }
    let bad = units[0].clone();
    units[0] = original;
    units.insert(1, edited(&bad, |s| s[0] |= 0x10));
    check(&units, None); // spare SPS
}

// NAL HRD only, both scales zero. Pairs are in whole units of
// 64 bits/s and 16 bits. VTM's original sample has one sublayer.
fn with_nal_schedule(profile: u8, tier: bool, level: u8, pairs: &[(u64, u64)]) -> Vec<VvcNalUnit> {
    let mut b = MsbBitWriter::new();
    b.write_bits(12, 0x800).unwrap();
    b.write_ue(pairs.len() as u64 - 1).unwrap();
    b.write_bit(true);
    b.write_ue(0).unwrap();
    for &(rate, size) in pairs {
        b.write_ue(rate - 1).unwrap();
        b.write_ue(size - 1).unwrap();
        b.write_bit(false);
    }
    b.write_bits(4, 1).unwrap(); // no fields, VUI or extension, then stop bit
    let mut units = vtm()[..7].to_vec();
    let sps = with_timing(&units[1], 1, 25, &b.into_vec());
    units[1] = edited(&sps, |s| {
        s[2] = profile << 1 | u8::from(tier);
        s[3] = level;
    });
    units
}

#[test]
fn independent_minima_and_profile_specific_factors() {
    const R: u64 = 13_200_000 / 64;
    const S: u64 = 13_200_000 / 16;
    for (rate, size, reason) in [
        (R, S, None),
        (R + 1, S, Some(NAL_RATE)),
        (R, S + 1, Some(NAL_SIZE)),
    ] {
        check(&with_nal_schedule(1, false, 64, &[(rate, size)]), reason);
    }
    // Each of A.4.1 g) and A.4.2 f) has its own existential index.
    // A transport might require a single usable pair, which isn't
    // required here.
    check(
        &with_nal_schedule(1, false, 64, &[(R, S + 1), (R + 1, S)]),
        None,
    );
    check(&with_nal_schedule(65, false, 64, &[(R + 1, S)]), None);
    check(
        &with_nal_schedule(65, false, 64, &[(1, S + 1)]),
        Some(NAL_SIZE),
    );
    check(&with_nal_schedule(1, false, 65, &[(R + 1, S + 1)]), None);
    check(
        &with_nal_schedule(1, false, 65, &[(22_000_000 / 64 + 1, 1)]),
        Some(NAL_RATE),
    );
    check(&with_nal_schedule(1, false, 255, &[(R + 1, S + 1)]), None);
    check(&with_nal_schedule(127, false, 64, &[(R + 1, S + 1)]), None);
    // Main 12 High tier 4 doubles the rate factor only.
    const HIGH: u64 = 1_320 * 30_000;
    check(
        &with_nal_schedule(2, true, 64, &[(2 * HIGH / 64, HIGH / 16)]),
        None,
    );
    check(
        &with_nal_schedule(2, true, 64, &[(2 * HIGH / 64, HIGH / 16 + 1)]),
        Some(NAL_SIZE),
    );
}

#[test]
fn vps_hrd_is_checked_only_when_its_multilayer_ols_is_witnessed() {
    let (mut units, _) = buffering::grouped_schedule();
    let original = units[2].clone();
    for (scale, reason) in [(14, None), (15, Some(VCL_RATE))] {
        // Main 10 Multilayer, level 3.1. VCL DU rate 7 * 2^(6 + scale)
        // crosses 10 Mbit/s. The VCL AU and both NAL rates still fit.
        units[2] = edited(&original, |v| {
            let at = v.len() - 6;
            assert_eq!(&v[at - 1..=at + 1], &[0xd0, 0, 0x12]);
            v[at] = scale;
        });
        let pair = external_au(&units[2], &units);
        if let Some(expected) = reason {
            assert!(
                matches!(pair, Err(VvcCodecError::InvalidPicture { reason }) if reason == expected),
                "{pair:?}"
            );
        } else {
            pair.unwrap();
        }
        assert_eq!(physical(units.clone()).err(), reason.map(|_| 11));
        external_au(&units[2], &units[..8]).unwrap();
    }
}
