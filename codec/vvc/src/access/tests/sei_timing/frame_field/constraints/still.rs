//! H.266 Annex A.1, A.3.1, A.3.2 and A.3.5. Still Picture profiles
//! limit the number of pictures in the operation point, not slice count.
use super::{dci::capability, *};

pub(super) fn signal(s: &mut [u8], profile: u8) {
    s[2] = (profile << 1) | (s[2] & 1);
}

#[test]
fn still_picture_checks_the_actual_sps_with_or_without_gci() {
    for id in [65, 66, 97, 98, 99] {
        // VTM 24 IDR + TRAIL + TRAIL. Only general_profile_idc changes.
        let mut units = vtm();
        units[1] = edited(&units[1], |s| signal(s, id));
        let payload = units[1].payload().clone();
        let report = VvcSequenceHeader::inspect_bytes(payload.clone());
        let ordinary =
            VvcSequenceHeader::decode_wire(&mut ByteReader::from_bytes(payload)).unwrap();
        assert_eq!(
            ordinary
                .prefix
                .profile_tier_level
                .as_ref()
                .unwrap()
                .general_profile_idc,
            id
        );
        assert_eq!(report.parsed.unwrap(), ordinary);
        let profile = report
            .tree
            .find_by_path("rbsp.seq_parameter_set_prefix.profile_tier_level.general_profile_idc")
            .unwrap();
        assert_eq!(profile.span.start, BitPos::new(2, 0));
        assert_eq!(
            report.tree.node_at_bit(profile.span.start),
            BitHit::Node(profile.id)
        );

        let mut readers = Readers::default();
        readers.picture(&units[..7], None);
        readers.picture(&units[7..10], Some(1));
        let mut two = two_slices();
        two[0] = edited(&two[0], |s| signal(s, id));
        readers.picture(&two, None);
    }

    let high = crate::access::tests::constraints::sample(|s| signal(s, 66));
    let mut readers = Readers::default();
    readers.picture(&high[..5], None);
    readers.picture(&high[5..7], Some(0));
}

#[test]
fn still_picture_ptl_binding_survives_cvss_but_not_redefinition() {
    let mut limited = vtm();
    limited[1] = edited(&limited[1], |s| signal(s, 65));
    for id in [1, 2, 33, 34, 35, 67] {
        let mut video = vtm();
        video[1] = edited(&video[1], |s| signal(s, id));
        let mut readers = Readers::default();
        readers.picture(&limited[..7], None);
        readers.picture(&video[..7], None);
        readers.picture(&video[7..10], None);
        readers.picture(&limited[..7], None);
        readers.picture(&limited[..7], Some(5));
    }
}

#[test]
fn still_picture_counts_both_pus_of_one_grouped_au() {
    let mut units = first(GROUPED, 13);
    // PTL 0 is unrestricted; PTL 1 covers the two-layer OLS.
    units[2] = edited(&units[2], |v| signal(&mut v[8..], 65));
    units[8] = edited(&units[8], |s| {
        signal(s, 1);
        s[4] &= !0x40;
    });
    let mut base = units[..8].to_vec();
    base[1] = nal(VvcNaluType::OpiNut, &[0xe5]);
    physical(base).unwrap();
    assert_eq!(physical(units.clone()).err(), Some(11));

    let plan = VvcIndependentSubBitstream::try_new(
        &units[2],
        VvcOperatingPoint::try_new(0, 0).unwrap(),
        units.iter().map(VvcNalUnit::header),
    )
    .unwrap();
    let err = plan.extract_au(units.iter().cloned().map(|n| (n, ())).collect());
    assert!(matches!(
        err,
        Err(VvcCodecError::InvalidPicture {
            reason: "Still Picture profile allows only one picture"
        })
    ));

    let survey = units.iter().map(VvcNalUnit::header).collect();
    let grouped =
        VvcOlsPlan::restore(&units[2], VvcOperatingPoint::try_new(1, 0).unwrap(), survey).unwrap();
    let mut reader = VvcLayeredAccessUnitAssembler::try_new(grouped).unwrap();
    for (i, n) in units.into_iter().enumerate() {
        assert!(reader.push(n, i).unwrap().is_none());
    }
    let mut at = None;
    let err = reader.finish_tracked(|&i| at = Some(i));
    assert!(matches!(
        err,
        Err(VvcCodecError::InvalidPicture {
            reason: "Still Picture profile allows only one picture"
        })
    ));
    assert_eq!(at, Some(11));
}

fn still(s: &mut [u8]) {
    signal(s, 65);
    s[4] |= 0x40;
}

#[test]
fn still_picture_dci_requires_one_candidate_for_the_whole_ols() {
    let covering = |s: &mut [u8]| {
        signal(s, 17);
        s[4] |= 0x40;
    };
    let no_idr = |s: &mut [u8]| {
        signal(s, 17);
        s[4] |= 0x40;
        s[6] |= 0x40;
    };
    for (dci, fail) in [
        (capability(&[still]), true),
        (capability(&[still, no_idr]), true),
        (capability(&[still, covering]), false),
    ] {
        let mut grouped = first(GROUPED, 13);
        grouped.insert(2, dci.clone());
        assert_eq!(physical(grouped).err(), fail.then_some(12));

        // Same two PUs in distinct one-layer OLSs are one picture apiece.
        let mut independent = first(SEPARATE, 15);
        independent.insert(2, dci);
        physical(independent).unwrap();
    }
    let units = vtm();
    let mut readers = Readers::default();
    readers.picture(&units[..7], None);
    readers.picture(&units[7..10], None);
    let mut third = units[10..].to_vec();
    third.insert(1, capability(&[still]));
    readers.picture(&third, Some(1));
}

#[test]
fn still_picture_counts_independent_ols_sharing_a_ptl_separately() {
    let mut units = first(SEPARATE, 15);
    units[2] = edited(&units[2], |v| {
        assert_eq!(v[5], 2);
        signal(&mut v[3..], 65);
    });
    for i in [3, 9] {
        units[i] = edited(&units[i], |s| signal(s, 65));
    }
    dci::check_independent_ptl(&units, "Still Picture profile allows only one picture");
}

#[test]
fn still_picture_only_counts_pictures_retained_in_each_temporal_subset() {
    for limit in [2u8, 3] {
        // Both PUs have TID 2. Only the second configuration retains
        // both in OLS 1, even though the requested OLS 0 drops both.
        let mut units = first(
            include_bytes!("../../../../../../tests/vtm-spatial.vvc"),
            19,
        );
        units[2] = edited(&units[2], |v| {
            v[3] = (v[3] & !3) | (limit >> 1);
            v[4] = (v[4] & 0x7f) | (limit << 7);
            assert_eq!(v[13], 0x22);
            signal(&mut v[11..], 65);
        });
        let result = crate::access::tests::constraints::external_au(&units[2], &units[14..19]);
        if limit == 2 {
            assert!(result.unwrap().is_empty());
        } else {
            assert!(matches!(
                result,
                Err(VvcCodecError::InvalidPicture {
                    reason: "Still Picture profile allows only one picture",
                })
            ));
        }
    }
}

#[test]
fn still_picture_dci_does_not_mix_repeated_candidates_across_pictures() {
    let units = vtm();
    let ordinary = |s: &mut [u8]| signal(s, 1);
    let no_idr = |s: &mut [u8]| {
        signal(s, 1);
        s[6] |= 0x40;
    };
    let no_trail = |s: &mut [u8]| {
        signal(s, 1);
        s[5] |= 4;
    };
    for (dci, fail) in [
        (capability(&[still]), true),
        (capability(&[still, still, no_idr, no_trail]), true),
        (capability(&[still, ordinary]), false),
    ] {
        let mut idr = units[..7].to_vec();
        idr.insert(1, dci);
        let mut readers = Readers::default();
        readers.picture(&idr, None);
        // The second IDR starts a new CVS. Its TRAIL must still be
        // covered by a candidate covering this second IDR too.
        readers.picture(&units[..7], None);
        readers.picture(&units[7..10], fail.then_some(1));
    }
}
