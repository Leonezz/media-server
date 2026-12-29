//! H.266 V4 D.3.2. Use the same real IDR and P pictures before and after
//! an externally signalled boundary. The BP is separate from the PT and DUI.
use super::*;
use wire_codec::{BitWrite, MsbBitWriter};

const DU: &[u8] = include_bytes!("../../../../tests/vtm-du.vvc");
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
struct Readers {
    single: VvcAccessUnitAssembler<usize>,
    physical: VvcAccessUnitSplitter<usize>,
}

impl Readers {
    fn picture(&mut self, units: &[VvcNalUnit], reject: Option<usize>) {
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
    let check = |bp: VvcNalUnit, fail: bool| {
        let mut next = p.to_vec();
        next.insert(0, bp.clone());
        let mut readers = Readers::default();
        readers.picture(idr, None);
        let mut checkpoint = readers.single.clone();
        readers.picture(&next, fail.then_some(0));
        // A confirmed IDR starts a fresh CVS, also after a failed AU.
        let mut fresh = idr.to_vec();
        fresh[2] = bp;
        readers.picture(&fresh, None);
        // An independently retained checkpoint still has the original sums.
        for (i, n) in next.iter().enumerate() {
            assert!(checkpoint.push(n.clone(), i).unwrap().is_none());
        }
        assert_eq!(checkpoint.finish_access_unit().is_err(), fail);
    };
    check(idr[2].clone(), false);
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
        check(period(widths, VALUES), true);
    }
    for i in (0..8).step_by(2) {
        let mut values = VALUES;
        values[i] += 1;
        check(period(WIDTHS, values), true);
        values[i + 1] -= 1;
        check(period(WIDTHS, values), false);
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
