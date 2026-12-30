//! H.266 V4 D.3.2. Use the same real IDR and P pictures before and after
//! an externally signalled boundary. The BP is separate from the PT and DUI.
use super::*;
use wire_codec::{BitWrite, MsbBitWriter};

#[path = "../../../../tests/support/du.rs"]
mod du;
pub(super) const DU: &[u8] = &du::compliant_du();
const WIDTHS: [u8; 5] = [16, 9, 9, 7, 16];
const VALUES: [u32; 8] = [45000; 8];

fn period(widths: [u8; 5], values: [u32; 8]) -> VvcNalUnit {
    let mut b = MsbBitWriter::new();
    b.write_bits(2, 3).unwrap();
    for width in &widths[..3] {
        b.write_bits(5, u64::from(width - 1)).unwrap();
    }
    b.write_bit(true);
    for width in &widths[3..] {
        b.write_bits(5, u64::from(width - 1)).unwrap();
    }
    b.write_bits(4, 0).unwrap();
    b.write_bits(u32::from(widths[1]), 0).unwrap();
    b.write_bits(3, 0).unwrap();
    b.write_ue(0).unwrap();
    for value in values {
        b.write_bits(u32::from(widths[0]), u64::from(value))
            .unwrap();
    }
    b.write_bit(false);
    if !b.bits_written().is_multiple_of(8) {
        b.write_bit(true);
    }
    let body = b.into_vec();
    prefix(0, [&[0, body.len() as u8][..], &body].concat())
}

#[test]
fn explicit_general_parameters_constrain_only_a_readable_period() {
    let nal = [0, 4, 0x80, 0, 0, 0xc8];
    let mut units = vtm()[..7].to_vec();
    let original = units[1].clone();
    units.insert(5, prefix(0, nal.to_vec()));
    let check = |units: &[VvcNalUnit], at: Option<usize>| {
        assert_eq!(
            VvcAccessUnit::try_new(None, units.to_vec()).is_err(),
            at.is_some()
        );
        assert_eq!(physical(units.to_vec()).err(), at);
    };
    // Annex C.1 permits the timing parameters to be provided separately.
    check(&units, None);
    units[1] = with_timing(&original, 1, 25, &[0x80, 0x09, 0xc2]);
    check(&units, None);
    // Same clock with no NAL or VCL HRD enabled.
    units[1] = with_timing(&original, 1, 25, &[0x31]);
    check(&units, Some(5));
    // A bounded, malformed payload is local without a consumer of its fields.
    units[5] = prefix(0, vec![0, 1, 0x59]);
    check(&units, None);
    // A BP referring to sublayer 2 cannot use the inferred TID-0 VPS.
    units[1] = original;
    units[5] = prefix(
        0,
        vec![0, 8, 0x46, 0x20, 0xbf, 0xe8, 0x96, 0x7f, 0xf9, 0xa8],
    );
    check(&units, Some(5));
    // A valid late BP follows the SLI detail budget and retains the same check.
    units[1] = with_timing(&units[1], 1, 25, &[0x31]);
    let mut late = [203, 1, 0x80].repeat(4096);
    late.extend(nal);
    units[5] = prefix(0, late);
    let VvcSyntax::Sei(sei) = units[5].syntax() else {
        panic!()
    };
    assert_eq!(sei.omitted_messages, 1);
    // Isolate the HRD check from the separate PU repetition limit.
    let sequence =
        VvcSequenceHeader::decode_wire(&mut ByteReader::from_bytes(units[1].payload().clone()))
            .unwrap();
    let mut history = assembler::CvsBuffering::default();
    let mut au = assembler::AuSei::new(1, 1, false, &assembler::TimingOls::INFERRED)
        .with_buffering(&mut history, true, assembler::BpLimits::sequence(&sequence));
    assert!(au.observe(&units[5]).is_err());
}

#[derive(Default)]
pub(super) struct Readers {
    single: VvcAccessUnitAssembler<usize>,
    physical: VvcAccessUnitSplitter<usize>,
}

impl Readers {
    pub(super) fn picture(&mut self, units: &[VvcNalUnit], reject: Option<usize>) {
        for (i, n) in units.iter().enumerate() {
            assert!(self.single.push(n.clone(), i).unwrap().is_none());
            assert!(self.physical.push(n.clone(), i).unwrap().is_none());
        }
        let mut at = None;
        let single = self.single.finish_tracked(|&id| at = Some(id), Err, |_| {});
        assert_eq!(single.is_err(), reject.is_some(), "{:?}", single.err());
        if reject.is_some() {
            assert_eq!(at, reject);
        }
        let mut at = None;
        let physical = self
            .physical
            .finish_access_unit_tracked(|&id| at = Some(id), Err);
        assert_eq!(physical.is_err(), reject.is_some(), "{:?}", physical.err());
        if reject.is_some() {
            assert_eq!(at, reject);
        }
    }
}

#[test]
fn widths_and_each_delay_plus_offset_are_stable_only_within_the_cvs() {
    let stream = first(DU, 17);
    let (idr, p) = stream.split_at(10);
    assert_eq!(idr[2], period(WIDTHS, VALUES));
    let check = |bp: VvcNalUnit, fail: bool, wider: Option<usize>| {
        let mut next = p.to_vec();
        next.insert(0, bp.clone());
        let mut readers = Readers::default();
        readers.picture(idr, None);
        let mut checkpoint = readers.single.clone();
        readers.picture(&next, fail.then_some(0));
        // A confirmed IDR starts a fresh CVS, also after a failed AU.
        let mut fresh = idr.to_vec();
        fresh[2] = bp;
        if matches!(wider, Some(1 | 2)) {
            // The original PT still carries a 9 + 9 + 8 bit body. A
            // wider BP consumes its alignment bit as a display bit.
            readers.picture(&fresh, Some(3));
            fresh[3] = prefix(0, vec![1, 4, 0, 0, 0, 0x10]);
        } else if wider == Some(3) {
            // An 8-bit increment consumes the second DUI's presence
            // flag. Its marker would then start a 16-bit output delay.
            readers.picture(&fresh, Some(7));
            fresh[4] = prefix(0, vec![130, 4, 0x99, 0x40, 0, 0x20]);
            fresh[7] = prefix(0, vec![130, 2, 0x40, 8]);
        } else if wider == Some(4) {
            // A 17-bit output delay consumes the first DUI's marker.
            readers.picture(&fresh, Some(4));
            fresh[4] = prefix(0, vec![130, 4, 0xb2, 0x80, 0, 0x20]);
        }
        readers.picture(&fresh, None);
        // An independently retained checkpoint still has the original sums.
        for (i, n) in next.iter().enumerate() {
            assert!(checkpoint.push(n.clone(), i).unwrap().is_none());
        }
        assert_eq!(checkpoint.finish_access_unit().is_err(), fail);
    };
    check(idr[2].clone(), false, None);
    // A new CVS can change a sum even without a preceding error or EOS.
    let mut updated = VALUES;
    updated[0] += 1;
    let mut next_idr = idr.to_vec();
    next_idr[2] = period(WIDTHS, updated);
    let mut readers = Readers::default();
    readers.picture(idr, None);
    readers.picture(&next_idr, None);
    for i in 0..WIDTHS.len() {
        let mut widths = WIDTHS;
        widths[i] += 1;
        check(period(widths, VALUES), true, Some(i));
    }
    for i in (0..8).step_by(2) {
        let mut values = VALUES;
        values[i] += 1;
        check(period(WIDTHS, values), true, None);
        values[i + 1] -= 1;
        check(period(WIDTHS, values), false, None);
    }
}

#[test]
fn nested_and_direct_bps_use_common_widths_but_their_own_cpb_schedule() {
    let stream = first(GROUPED, 18);
    let mut idr = stream[..13].to_vec();
    // Base-only OLS 0. A direct BP in this CVS applies to OLS 1.
    idr.insert(6, prefix(0, vec![133, 7, 0xb8, 0, 4, 0x80, 0, 0, 0xc8]));
    for (body, reject) in [
        (vec![0, 4, 0x80, 0, 0, 0xe8], false),
        (vec![0, 4, 0x80, 1, 0, 0xe8], true),
        (vec![133, 7, 0x97, 0, 4, 0x80, 0, 0, 0xc8], false),
        (vec![133, 7, 0x97, 0, 4, 0x80, 0, 0, 0xe8], true),
    ] {
        let mut splitter = VvcAccessUnitSplitter::default();
        let mut p = stream[13..].to_vec();
        p.insert(1, prefix(0, body));
        for (units, bad) in [(&idr, false), (&p, reject)] {
            for (i, n) in units.iter().enumerate() {
                assert!(splitter.push(n.clone(), i).unwrap().is_none());
            }
            let mut at = None;
            let result = splitter.finish_access_unit_tracked(|&id| at = Some(id), Err);
            assert_eq!(result.is_err(), bad, "{:?}", result.err());
            if bad {
                assert_eq!(at, Some(1));
            }
        }
    }
}

#[test]
fn cross_au_subpicture_intersections_include_singleton_inference() {
    let stream = first(GROUPED, 13);
    let video =
        VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(stream[2].payload().clone()))
            .unwrap();
    let map = assembler::TimingOls::explicit(&video);
    let sps =
        VvcSequenceHeader::decode_wire(&mut ByteReader::from_bytes(stream[3].payload().clone()))
            .unwrap();
    let limits = assembler::BpLimits::sequence(&sps);
    let part = |id: u16, offset| {
        let [a, b] = id.to_be_bytes();
        prefix(0, vec![133, 8, a, b, 0, 4, 0x80, 0, 0, offset])
    };
    let one = part(0xfa60, 0xc8);
    let three = part(0xfae0, 0xe8);
    let both = part(0xf49e, 0xe8);
    let all = prefix(0, vec![133, 7, 0xb8, 0, 4, 0x80, 0, 0, 0xc8]);
    for (single, second, bad) in [
        (0, &one, false),
        (0, &three, false),
        (1, &three, true),
        (2, &three, false),
        (0, &both, true),
    ] {
        let mut state = assembler::CvsBuffering::default();
        let mut observe = |nal, start| {
            assembler::AuSei::new(3, single, false, &map)
                .with_buffering(&mut state, start, limits)
                .observe(nal)
        };
        observe(&one, true).unwrap();
        assert_eq!(observe(second, false).is_err(), bad);
        if !bad {
            assert_eq!(observe(&all, false).is_err(), second == &three);
        }
    }
}

// Both HRDs present, one CPB each, scales (bit_rate, size, DU size) =
// (0, 1, 2). NAL: 32 bits / 64 bps, DU 64 / 256. VCL: 32 / 192,
// DU 64 / 448. VCL DU duration is 12857 + 1/7 ticks, not 12858.
const SCHEDULE: &[u8] = &[0xd0, 0x00, 0x12, 0xfc, 0x87, 0x9c, 0x20];
const LIMITS: [u32; 8] = [45000, 65535, 22500, 65535, 15000, 65535, 12857, 65535];

#[test]
fn sps_delay_limits_follow_the_matching_schedule_not_the_offsets() {
    let mut units = vtm()[..7].to_vec();
    let original = units[1].clone();
    units[1] = with_timing(&original, 1, 25, SCHEDULE);
    units.insert(5, period(WIDTHS, LIMITS));
    let mut readers = Readers::default();
    readers.picture(&units, None);
    for i in (0..8).step_by(2) {
        let mut above = LIMITS;
        above[i] += 1;
        let mut bad = units.clone();
        bad[5] = period(WIDTHS, above);
        readers.picture(&bad, Some(5));
        // No in-band HRD, so no proof of a duration violation.
        bad[1] = original.clone();
        readers.picture(&bad, None);
    }
}

#[test]
fn bp_eligibility_uses_the_attached_ph_and_all_of_its_slices() {
    let stream = first(DU, 17);
    let (idr, p) = stream.split_at(10);
    let mut readers = Readers::default();
    for non_reference in [false, true] {
        readers.picture(idr, None);
        let mut next = p.to_vec();
        assert_eq!(next[2].header().nal_unit_type, VvcNaluType::PhNut);
        if non_reference {
            next[2] = edited(&next[2], |b| b[0] |= 0x40);
        }
        assert_eq!(
            next[2].picture_header().unwrap().ph_non_ref_pic_flag,
            non_reference
        );
        next.insert(0, idr[2].clone());
        readers.picture(&next, non_reference.then_some(0));
    }
}

#[test]
fn discardable_and_alternative_bp_constraints_follow_the_target_ols() {
    let stream = first(GROUPED, 18);
    let check = |base_only: bool, non_reference: [bool; 2], alt: bool, bad: bool| {
        let mut splitter = VvcAccessUnitSplitter::default();
        let mut next = stream[13..].to_vec();
        for (i, flag) in [1, 3].into_iter().zip(non_reference) {
            if flag {
                next[i] = edited(&next[i], |b| b[0] |= 0x20); // embedded PH
            }
            assert_eq!(next[i].picture_header().unwrap().ph_non_ref_pic_flag, flag);
        }
        // Presence of bp_use_alt_cpb_params_flag is restricted even
        // when its value is zero (1101 0100 vs 1100 1000).
        let mut bp = vec![0, 4, 0x80, 0, 0, if alt { 0xd4 } else { 0xc8 }];
        if base_only {
            bp.splice(..0, [133, 7, 0xb8]);
        }
        next.insert(1, prefix(0, bp));
        for (units, bad) in [(&stream[..13], false), (&next[..], bad)] {
            for (i, nal) in units.iter().enumerate() {
                assert!(splitter.push(nal.clone(), i).unwrap().is_none());
            }
            let mut at = None;
            let result = splitter.finish_access_unit_tracked(|&id| at = Some(id), Err);
            assert_eq!(result.is_err(), bad, "{:?}", result.err());
            if bad {
                assert_eq!(at, Some(1));
            }
        }
    };
    // A reference in layer 1 counts for the full OLS, not OLS 0.
    check(false, [true, false], false, false);
    check(true, [true, false], false, true);
    check(true, [false, true], false, false);
    check(false, [true, true], false, true);
    check(false, [false, false], true, true);
    check(true, [false, false], true, true);
    let mut idr = stream[..13].to_vec();
    idr.insert(6, prefix(0, vec![0, 4, 0x80, 0, 0, 0xd4]));
    assert!(physical(idr).is_ok());
    // GDR is also eligible even when it has a nonzero recovery count.
    let mut gdr = first(include_bytes!("../../../../tests/vtm-gdr-p.vvc"), 6);
    gdr.insert(5, prefix(0, vec![0, 4, 0x80, 0, 0, 0xd4]));
    Readers::default().picture(&gdr, None);
}

#[test]
fn pending_sps_replacement_cannot_change_the_previous_delay_bound() {
    let stream = vtm();
    let signalled = with_timing(&stream[1], 1, 25, SCHEDULE);
    for strict_first in [true, false] {
        let mut start = stream[..7].to_vec();
        let mut following = stream[1..=5].to_vec(); // no AUD to force early completion
        if strict_first {
            start[1] = signalled.clone();
        } else {
            following[0] = signalled.clone();
        }
        let mut above = LIMITS;
        above[0] += 1;
        start.insert(5, period(WIDTHS, above));
        let mut splitter = VvcAccessUnitSplitter::default();
        let mut at = None;
        let mut push = |i, n| splitter.push_tracked(n, i, |&t| at = Some(t), Err, |_| {});
        let last = following.pop().unwrap();
        for (i, n) in start.into_iter().chain(following).enumerate() {
            assert!(push(i, n).unwrap().is_none());
        }
        let result = push(100, last);
        if strict_first {
            assert!(result.is_err());
            assert_eq!(at, Some(5));
        } else {
            assert!(result.unwrap().is_some());
            assert!(splitter.finish().unwrap().is_some());
        }
    }
}

pub(super) fn grouped_schedule() -> (Vec<VvcNalUnit>, VvcNalUnit) {
    use wire_codec::ebsp::{rbsp_vec_to_ebsp_bytes, unescape_ebsp_to_rbsp};
    let mut source = first(GROUPED, 13);
    // Insert the same schedule as SCHEDULE into OLS 1 of VTM's VPS.
    // vps_timing_hrd_params_present_flag changes at RBSP bit 159.
    let mut body = unescape_ebsp_to_rbsp(source[2].payload()).into_owned();
    assert_eq!(body.split_off(19), [0x56, 0x40]);
    body.push(0x57);
    body.extend(1u32.to_be_bytes());
    body.extend(25u32.to_be_bytes());
    body.extend([0xd0, 0, 0x12, 0xfe, 0x43, 0xce, 0x40]);
    source[2] = VvcNalUnit::try_new(source[2].header(), rbsp_vec_to_ebsp_bytes(body)).unwrap();
    (source, period(WIDTHS, LIMITS))
}

#[test]
fn vps_table_applies_only_to_its_multilayer_ols_before_extraction() {
    use wire_codec::ebsp::unescape_ebsp_to_rbsp;
    let (source, valid) = grouped_schedule();
    let survey: VvcLayerSurvey = source.iter().map(VvcNalUnit::header).collect();
    let intact = physical(source.clone()).unwrap();
    let plan = survey
        .select(
            &intact,
            Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
            None,
        )
        .unwrap();
    let check = |nal: VvcNalUnit, reject: bool| {
        let mut units = source.clone();
        units.insert(6, nal);
        assert_eq!(
            physical(units.clone()).err(),
            reject.then_some(6),
            "BP header {:02x?}",
            &units[6].payload()[..4]
        );
        let extracted = plan.extract_au(units.into_iter().zip(0..).collect());
        assert_eq!(extracted.is_err(), reject, "{:?}", extracted.err());
    };
    check(valid, false);
    let mut over = LIMITS;
    over[6] += 1;
    let late = period(WIDTHS, over);
    check(late.clone(), true);
    let rbsp = unescape_ebsp_to_rbsp(late.payload());
    let nested = &rbsp[..rbsp.len() - 1];
    let wrapped = |ids: &[u8]| {
        let len = (ids.len() + nested.len()) as u8;
        prefix(0, [&[133, len][..], ids, nested].concat())
    };
    // OLS 0 uses its SPS, which carries no CPB schedule.
    check(wrapped(&[0xb8]), false);
    // This wrapper names both OLSs, including the one with the DU bound.
    check(wrapped(&[0x97]), true);
    // C.7 derives a separate schedule for an explicit subpicture.
    // D.6.2 allows only a zero delta for a two-OLS VPS. Name both.
    check(wrapped(&[0xd7, 0xa0]), false);
}
