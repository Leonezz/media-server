//! VTM 24.0, independent 64×64 IDR and P picture slices. The BP, PT and
//! filler lengths set exact H.266 V4 §C.2.2 arrival boundaries. The Annex B
//! packets and their NAL projection decode to the same pictures.
use crate::{
    VvcAccessUnit, VvcAccessUnitAssembler, VvcAnnexB, VvcCodecError, VvcNaluType,
    access::{VvcHrdClock, VvcHrdInput},
};
use wire_codec::WireDecode;

use VvcNaluType::{EobNut, FdNut, SuffixSeiNut};

const UNDER: &str = "VVC coded picture buffer underflow";
const OVER: &str = "VVC coded picture buffer overflow";

#[derive(Clone, Copy)]
enum Source {
    Unmeasured,
    Nals,
    AnnexB,
}
use Source::{AnnexB, Nals, Unmeasured};

type Failure = (usize, VvcNaluType, &'static str);

fn assemble(data: &[u8], source: Source) -> Vec<VvcAccessUnit<VvcNaluType>> {
    let mut reader = VvcAccessUnitAssembler::default();
    let mut units = Vec::new();
    for u in VvcAnnexB::decode_exact(data).unwrap().units() {
        let kind = u.nal.header().nal_unit_type;
        units.extend(
            match source {
                Unmeasured => reader.push(u.nal.clone(), kind),
                Nals => reader.push_input(VvcHrdInput::NalUnitStream(u.nal.clone()), kind),
                AnnexB => reader.push_input(VvcHrdInput::AnnexB(u.clone()), kind),
            }
            .unwrap(),
        );
    }
    units.extend(reader.finish().unwrap());
    units
}

fn check(data: &[u8], source: Source) -> Result<(Vec<u64>, bool), Failure> {
    let units = assemble(data, source);
    let mut clock = VvcHrdClock::default();
    let mut removals = Vec::new();
    for (i, au) in units.iter().enumerate() {
        let before = (clock.nominal_time(), clock.cpb_occupancy_complete());
        let mut at = None;
        match clock.observe_tracked(au, |&n| at = Some(n)) {
            Ok(Some(time)) => {
                assert!(at.is_none());
                removals.push(time.removal);
            }
            Err(VvcCodecError::InvalidPicture { reason }) => {
                assert_eq!(
                    before,
                    (clock.nominal_time(), clock.cpb_occupancy_complete())
                );
                return Err((i, at.unwrap(), reason));
            }
            unexpected => panic!("{unexpected:?}"),
        }
    }
    Ok((removals, clock.cpb_occupancy_complete()))
}

#[test]
fn type_i_checks_cumulative_arrivals_without_transport_evidence() {
    // At 128 kbit/s and 600 Hz, delay 450/90000 admits 80 bytes
    // initially, then 160 by tick 3. AU 0 uses 60 and AU 1 uses 100.
    let cbr = include_bytes!("../../../../tests/vtm-hrd-vcl-au1-eq.vvc");
    let mut late = cbr.to_vec();
    late.insert(348, 0xff);
    // At the second removal the VBR window holds 70 + 186 bytes.
    let vbr = include_bytes!("../../../../tests/vtm-hrd-vcl-vbr-eq.vvc");
    let mut full = vbr.to_vec();
    full.insert(532, 0xff);
    for mode in [Unmeasured, Nals, AnnexB] {
        assert_eq!(check(cbr, mode), Ok((vec![0, 3, 6], true)));
        assert_eq!(check(&late, mode), Err((1, FdNut, UNDER)));
        assert_eq!(check(vbr, mode), Ok((vec![0, 3, 6], true)));
        assert_eq!(check(&full, mode), Err((2, FdNut, OVER)));
    }
}

#[test]
fn type_ii_uses_the_declared_representation_at_each_removal() {
    // CBR 288 kbit/s, initial delay 1280/90000. AU 0 is 512 bytes
    // with the original framing and 489 bytes without it.
    let first = include_bytes!("../../../../tests/vtm-hrd-nal-au0-eq.vvc");
    let mut more = first.to_vec();
    assert_eq!(check(first, AnnexB), Ok((vec![0, 3], true)));
    more.insert(0, 0);
    assert_eq!(check(&more, AnnexB), Err((0, SuffixSeiNut, UNDER)));
    more.splice(220..220, std::iter::repeat_n(0xff, 23));
    assert_eq!(check(&more, Nals), Ok((vec![0, 3], true)));
    more.insert(220, 0xff);
    assert_eq!(check(&more, Nals), Err((0, SuffixSeiNut, UNDER)));
    assert_eq!(check(&more, Unmeasured), Ok((vec![0, 3], false)));

    let second = include_bytes!("../../../../tests/vtm-hrd-nal-au1-eq.vvc");
    assert_eq!(check(second, AnnexB), Ok((vec![0, 3], true)));
    let mut more = second.to_vec();
    more.insert(687, 0);
    assert_eq!(check(&more, AnnexB), Err((1, EobNut, UNDER)));
    assert_eq!(check(&more, Nals), Ok((vec![0, 3], true)));
}

#[test]
fn framing_can_move_arrivals_past_a_previous_removal() {
    // 419 + 300 + 300: one byte too many just before tick 7.
    // With one more byte at the head only 512 remain at that instant.
    let bytes = include_bytes!("../../../../tests/vtm-hrd-nal-prefix-eq.vvc");
    let mut more = bytes.to_vec();
    more.insert(0, 0);
    assert_eq!(check(bytes, AnnexB), Err((2, FdNut, OVER)));
    assert_eq!(check(&more, AnnexB), Ok((vec![0, 7, 10], true)));
    assert_eq!(check(&more, Nals), Err((2, FdNut, OVER)));
}

#[test]
fn both_conformance_points_use_the_first_physical_crossing() {
    let bytes = include_bytes!("../../../../tests/vtm-hrd-dual-v0-n0.vvc");
    // The first AU is exactly 80 VCL and 400 Annex B bytes, including
    // the 72 leading zero bytes already in the stream.
    let mut both = bytes.to_vec();
    assert_eq!(check(&both, AnnexB), Ok((vec![0, 3], true)));
    both.insert(0, 0);
    assert_eq!(check(&both, AnnexB), Err((0, SuffixSeiNut, UNDER)));
    assert_eq!(check(&both, Nals), Ok((vec![0, 3], true)));
    assert_eq!(check(&both, Unmeasured), Ok((vec![0, 3], false)));
    // Exceeding the VCL bound in the filler precedes the Type II failure.
    both.insert(308, 0xff);
    for mode in [AnnexB, Nals, Unmeasured] {
        assert_eq!(check(&both, mode), Err((0, FdNut, UNDER)));
    }
}

#[test]
fn rejoining_at_a_bp_cannot_certify_the_skipped_interval() {
    let bytes = include_bytes!("../../../../tests/vtm-hrd-nal-au0-eq.vvc");
    for first in [AnnexB, Unmeasured] {
        let mut clock = VvcHrdClock::default();
        let initial = assemble(bytes, first);
        clock.observe(&initial[0]).unwrap().unwrap();
        assert_eq!(clock.cpb_occupancy_complete(), matches!(first, AnnexB));
        // A fresh assembler has no ordering evidence for the join. The BP
        // admits a fresh arrival calculation only for its own interval.
        for au in assemble(bytes, AnnexB) {
            clock.observe(&au).unwrap().unwrap();
            assert!(!clock.cpb_occupancy_complete());
        }
    }
}
