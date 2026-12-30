//! H.266 §§7.4.3.1, 7.4.3.3 and 7.4.4.1. Fields in actual PTL scopes.
use super::*;
use crate::access::tests::constraints::{aps_free_idr, external_au, sample};
use wire_codec::{
    WireEncode,
    ebsp::{rbsp_vec_to_ebsp_bytes, unescape_ebsp_to_rbsp},
};

fn field_au(frame_only: bool) -> Vec<VvcNalUnit> {
    let mut units = vtm()[..7].to_vec();
    units[1] = edited(&units[1], |s| {
        if !frame_only {
            s[4] &= !0x80;
        }
        s[110] |= 0x80; // sps_field_seq_flag
    });
    units.insert(5, prefix(0, vec![168, 1, 0x92]));
    units
}

#[test]
fn frame_only_sps_requires_actual_activation() {
    let field = field_au(true);
    // The bare SPS still exposes both original bits with no picture context.
    let sps = &field[1];
    let report = VvcSequenceHeader::inspect_bytes(sps.payload().clone());
    let plain =
        VvcSequenceHeader::decode_wire(&mut ByteReader::from_bytes(sps.payload().clone())).unwrap();
    assert_eq!(report.parsed.unwrap(), plain);
    assert!(plain.sps_field_seq_flag);
    assert!(
        plain
            .prefix
            .profile_tier_level
            .unwrap()
            .ptl_frame_only_constraint_flag
    );
    assert!(VvcAccessUnit::try_new(None, field.clone()).is_err());
    assert_eq!(physical(field.clone()).err(), Some(6));
    let mut config = VvcAccessUnitAssembler::<()>::try_with_parameter_sets(&field[1..5]).unwrap();
    config.push(field[5].clone(), ()).unwrap();
    assert!(config.push(field[6].clone(), ()).is_err());
    // The same record with a different ID is never referenced by the PU.
    let mut ordinary = vtm()[..7].to_vec();
    ordinary.insert(2, edited(sps, |s| s[0] |= 0x10));
    Readers::default().picture(&ordinary, None);
    Readers::default().picture(&field_au(false), None);
}

fn dci(alternative: bool) -> VvcNalUnit {
    if alternative {
        nal(
            VvcNaluType::DciNut,
            &[1, 2, 0x33, 0x80, 0, 2, 0x33, 0, 0, 0x40],
        )
    } else {
        nal(VvcNaluType::DciNut, &[0, 2, 0x33, 0x80, 0, 0x40])
    }
}

#[test]
fn frame_only_dci_uses_every_alternative_and_crosses_cvs_boundaries() {
    for alternative in [false, true] {
        let mut readers = Readers::default();
        let mut initial = vtm()[..7].to_vec();
        initial.insert(1, dci(alternative));
        readers.picture(&initial, None);
        let field = field_au(false);
        readers.picture(&field, (!alternative).then_some(6));
        // A different bitstream after a rejected AU has no DCI history.
        readers.picture(&field, None);
        let mut first = field.clone();
        first.insert(1, dci(alternative));
        Readers::default().picture(&first, (!alternative).then_some(7));
        // A reader may begin before a repeated DCI. The DCI itself
        // then proves the contradiction with an earlier field.
        let mut late = Readers::default();
        late.picture(&field, None);
        late.picture(&initial, (!alternative).then_some(1));
    }
    let mut ignored = field_au(false);
    let dci = dci(false);
    let mut header = dci.header();
    header.nuh_reserved_zero_bit = true;
    ignored.insert(
        1,
        VvcNalUnit::try_new(header, dci.payload().clone()).unwrap(),
    );
    Readers::default().picture(&ignored, None);
}

fn grouped_field(frame_only: bool) -> Vec<VvcNalUnit> {
    let mut units = first(GROUPED, 13);
    // Lower-only OLS 0 remains frame-only. The upper SPS is used by OLS 1.
    if !frame_only {
        units[2] = edited(&units[2], |v| v[12] &= !0x80);
    }
    units[8] = edited(&units[8], |s| {
        s[4] &= !0x80;
        s[109] |= 1;
    });
    units.insert(11, prefix(1, vec![168, 1, 0x92]));
    units
}

#[test]
fn frame_only_vps_checks_the_ols_including_the_picture_before_projection() {
    for frame_only in [false, true] {
        let mut units = grouped_field(frame_only);
        // An SPS may arrive before its VPS, which must be available at PH.
        units.swap(2, 3);
        assert_eq!(physical(units.clone()).err(), frame_only.then_some(12));
        let config = VvcConfig::try_from_active_parameter_sets_in_layer(
            [&units[3], &units[8], &units[9], &units[10]],
            VvcLayerId::try_from(1).unwrap(),
        )
        .unwrap();
        let ctx = VvcNalContext::Picture {
            config: &config,
            picture_header: None,
        };
        let raw = units[12].encode_to_bytes().unwrap();
        let report = VvcInspectedNal::inspect_bytes_with(raw.clone(), ctx);
        let ordinary = VvcInspectedNal::decode_wire_with(&mut ByteReader::from_bytes(raw), ctx);
        assert_eq!(ordinary.is_err(), frame_only);
        assert_eq!(
            report.parsed.map_err(|e| e.to_string()),
            ordinary.map_err(|e| e.to_string())
        );
    }
    let mut units = grouped_field(false);
    // An unrelated VPS cannot impose a frame-only restriction.
    units.insert(
        3,
        edited(&units[2], |v| {
            v[0] ^= 0x30;
            v[12] |= 0x80;
        }),
    );
    assert!(physical(units).is_ok());
}

#[test]
fn frame_only_reference_layer_uses_the_actual_sublayer_limit() {
    use crate::access::layers::immediate_refresh;
    use VvcNaluType::*;
    for limit in [0, 2] {
        let mut data = video::EXPLICIT.to_vec();
        // PTL 0 applies to OLS 0 and 2. PTL 1, used by OLSs 1 and 3,
        // permits fields. Layer index 1 is a reference in OLS 2.
        data[22] &= !0x80;
        if limit == 0 {
            data[5] &= !0x08; // vps_max_tid_il_ref_pics_plus1[2][1] = 0
        }
        let mut video =
            VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(data.into())).unwrap();
        assert_eq!(video.output_layer_sets[2].sublayers[1], Some(limit));
        let rules = video
            .layer_binding(video.layer_id(1).unwrap())
            .unwrap()
            .rules;
        for tid in 0..=2 {
            assert_eq!(rules.check_field_picture(tid, false).is_err(), tid < limit);
        }
        for (kind, mixed, recovery, immediate) in [
            (CraNut, false, None, true),
            (IdrNLp, true, None, false),
            (GdrNut, false, Some(0), true),
            (GdrNut, false, Some(1), false),
        ] {
            assert_eq!(immediate_refresh(kind, mixed, recovery), immediate);
            assert_eq!(
                rules.check_field_picture(0, immediate).is_err(),
                limit > 0 || immediate
            );
        }
        // Isolate the layer's reference role in OLS 2. A DCI applies
        // to every OLS but not to an ordinary PU removed from them all.
        let layer = video.layer_id(1).unwrap();
        let all = assembler::TimingOls::explicit(&video);
        assert!(all.picture_profiles(layer, 2, false).next().is_some());
        video.output_layer_sets.truncate(3);
        video.output_layer_sets.remove(1);
        let reference = assembler::TimingOls::explicit(&video);
        assert!(reference.picture_profiles(layer, 0, true).next().is_some());
        for tid in 0..=2 {
            assert_eq!(
                reference
                    .picture_profiles(layer, tid, false)
                    .next()
                    .is_some(),
                tid < limit
            );
        }
    }
}

#[test]
fn bitstream_profile_dci_must_match_across_cvs_boundaries() {
    let mut units = vtm()[..7].to_vec();
    units.insert(1, dci(false));
    let mut readers = Readers::default();
    readers.picture(&units, None);
    // A new source layer in the NAL header does not change DCI content.
    let mut header = units[1].header();
    header.nuh_layer_id = VvcLayerId::try_from(17).unwrap();
    units[1] = VvcNalUnit::try_new(header, units[1].payload().clone()).unwrap();
    readers.picture(&units, None);
    units[1] = edited(&units[1], |p| p[2] = 0x40);
    readers.picture(&units, Some(1));
    // Failure starts a fresh reader. No previous DCI can be inherited.
    readers.picture(&units, None);
}

#[test]
fn bitstream_profile_uses_the_whole_dci_payload_after_discard() {
    let mut units = vtm()[..7].to_vec();
    let extension = edited(&dci(false), |p| p[5] = 0xa0);
    let other = edited(&extension, |p| p[5] = 0xe0);
    assert_eq!(extension.syntax(), other.syntax());
    units.insert(1, extension.clone());
    let mut header = other.header();
    header.nuh_reserved_zero_bit = true;
    units.insert(
        2,
        VvcNalUnit::try_new(header, other.payload().clone()).unwrap(),
    );
    units.insert(3, extension);
    Readers::default().picture(&units, None);
    units[3] = other;
    Readers::default().picture(&units, Some(3));
}

#[test]
fn bitstream_profile_eos_keeps_the_dci_and_eob_ends_the_bitstream() {
    let mut units = vtm()[..7].to_vec();
    units.insert(1, dci(false));
    let mut first = units.clone();
    first.push(nal(VvcNaluType::EosNut, &[]));
    let mut readers = Readers::default();
    readers.picture(&first, None);
    units[1] = dci(true);
    readers.picture(&units, Some(1));

    let mut single = VvcAccessUnitAssembler::default();
    let mut split = VvcAccessUnitSplitter::default();
    for nal in first {
        assert!(single.push(nal.clone(), ()).unwrap().is_none());
        assert!(split.push(nal, ()).unwrap().is_none());
    }
    let eob = nal(VvcNaluType::EobNut, &[]);
    assert!(single.push(eob.clone(), ()).unwrap().is_none());
    assert!(split.push(eob, ()).unwrap().is_some());
    assert!(single.finish_access_unit().unwrap().is_some());
    assert!(single.push(units[1].clone(), ()).is_err());
    assert!(split.push(units[1].clone(), ()).is_err());
    single.reset();
    for n in units {
        assert!(single.push(n, ()).unwrap().is_none());
    }
    assert!(single.finish().unwrap().is_some());
}

#[test]
fn bitstream_profile_vps_checks_real_layers_in_one_ols() {
    // The VTM stream with two single-layer OLSs is allowed.
    assert!(physical(first(SEPARATE, 15)).is_ok());
    let mut units = first(GROUPED, 13);
    assert!(physical(units.clone()).is_ok());
    // PTL 1 now excludes a second layer in the OLS containing 0 and 1.
    units[2] = edited(&units[2], |p| p[12] &= !0x40);
    // The declaration alone is insufficient: the upper layer can be absent.
    assert!(physical(units[..8].to_vec()).is_ok());
    let mut separate = first(SEPARATE, 15);
    separate.insert(3, edited(&units[2], |p| p[0] ^= 0x30));
    assert!(physical(separate).is_ok());
    assert_eq!(physical(units).err(), Some(11));
}

fn alternatives(together: bool) -> VvcNalUnit {
    // First PTL permits fields in a single layer. The second permits
    // multiple layers, optionally including fields.
    let n = nal(
        VvcNaluType::DciNut,
        &[1, 2, 0x33, 0, 0, 0x22, 0x33, 0xc0, 0, 0x40],
    );
    if together {
        edited(&n, |p| p[7] &= !0x80)
    } else {
        n
    }
}

#[test]
fn bitstream_profile_dci_needs_one_compatible_alternative_per_ols() {
    let mut units = first(SEPARATE, 15);
    units.insert(2, dci(false));
    assert!(physical(units).is_ok());
    let mut units = first(GROUPED, 13);
    units.insert(2, dci(false));
    assert_eq!(physical(units).err(), Some(12));
    for together in [false, true] {
        let mut units = grouped_field(false);
        units.insert(2, alternatives(together));
        assert_eq!(physical(units).err(), (!together).then_some(13));

        // The field is in the first layer, before any evidence of
        // the second. One PTL must still cover both requirements.
        let mut units = first(GROUPED, 13);
        units[2] = edited(&units[2], |p| {
            p[8] &= !0x80;
            p[12] &= !0x80;
        });
        units[3] = edited(&units[3], |s| {
            s[4] &= !0x80;
            s[109] |= 1;
        });
        units.insert(6, prefix(0, vec![168, 1, 0x92]));
        units.insert(2, alternatives(together));
        assert_eq!(physical(units).err(), (!together).then_some(13));
    }
}

#[test]
fn bitstream_profile_late_dci_observes_the_requirements_of_each_prior_cvs() {
    let mut layered = first(GROUPED, 13);
    layered.remove(1); // No inherited OPI at the new single-layer CVS.
    let mut layered_fields = grouped_field(false);
    layered_fields.remove(1);
    for (mut first, mut second, signalled, reject) in [
        // Multi-layer frames and single-layer fields in different CVSs.
        (layered.clone(), field_au(false), alternatives(false), false),
        (field_au(false), layered.clone(), alternatives(false), false),
        // A DCI that cannot cover the first CVS is still a conflict.
        (layered, field_au(false), dci(true), true),
        (layered_fields, field_au(false), alternatives(false), true),
    ] {
        let mut reader = VvcAccessUnitSplitter::default();
        first.push(nal(VvcNaluType::EosNut, &[]));
        second.insert(1, signalled);
        for (group, fail) in [(first, false), (second, reject)] {
            for (index, unit) in group.into_iter().enumerate() {
                assert!(reader.push(unit, index).unwrap().is_none());
            }
            let mut at = None;
            let result = reader.finish_access_unit_tracked(|&i| at = Some(i), Err);
            assert_eq!(result.is_err(), fail, "{:?}", result.err());
            if fail {
                assert_eq!(at, Some(1));
            }
        }
    }
}

#[test]
fn bitstream_profile_dci_fits_the_existing_parameter_record_limit() {
    for extra in [0, 1] {
        let mut payload = dci(false).payload().to_vec();
        payload[5] = 0x80; // dci_extension_flag
        payload.resize(
            VvcConfig::MAX_PARAMETER_BYTES + extra - VvcNaluHeader::LEN,
            0x80,
        );
        let dci =
            VvcNalUnit::try_new(VvcNaluHeader::new(VvcNaluType::DciNut), payload.into()).unwrap();
        let mut units = vtm()[..7].to_vec();
        units.insert(1, dci);
        Readers::default().picture(&units, (extra != 0).then_some(1));
    }
}

#[test]
fn bitstream_profile_unchecked_extraction_checks_before_dropping_the_upper_layer() {
    let check = |units: Vec<VvcNalUnit>| {
        let plan = VvcIndependentSubBitstream::try_new(
            &units[2],
            VvcOperatingPoint::try_new(0, 0).unwrap(),
            units.iter().map(VvcNalUnit::header),
        )
        .unwrap();
        plan.extract_au(units.into_iter().zip(0..).collect())
            .is_ok()
    };
    let mut units = first(GROUPED, 13);
    assert!(check(units.clone()));
    units[2] = edited(&units[2], |p| p[12] &= !0x40);
    assert!(!check(units));
    let mut units = first(GROUPED, 13);
    units.insert(3, dci(false));
    assert!(!check(units));
    let mut units = first(SEPARATE, 15);
    units.insert(9, dci(false));
    units.insert(3, dci(false));
    assert!(check(units.clone()));
    units[10] = dci(true);
    assert!(!check(units));
}

#[test]
fn bitstream_profile_dci_cannot_be_carried_by_a_temporally_removed_au() {
    let units = first(include_bytes!("../../../../../tests/vvenc-b.vvc"), 4);
    let initial = physical(units[..3].to_vec()).unwrap();
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let plan = survey
        .select(
            &initial,
            Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
            None,
        )
        .unwrap();
    let vcl = units[3].clone();
    assert_eq!(vcl.header().temporal_id(), 3);
    assert!(plan.extract_au(vec![(vcl.clone(), ())]).unwrap().is_empty());
    // §7.4.2.2 requires the containing AU to have temporal ID 0 too.
    assert!(plan.extract_au(vec![(dci(false), ()), (vcl, ())]).is_err());
}

#[test]
fn bitstream_profile_zero_sublayers_only_count_an_immediate_recovery() {
    use crate::access::{constraints::dci::DciProfiles, layers::bit};
    let mut data = video::EXPLICIT.to_vec();
    data[5] &= !0x08; // OLS 2 has no ordinary sublayers from layer index 1.
    data[12] &= !0x40; // Only PTL 0 (OLSs 0 and 2) excludes multiple layers.
    let video = VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(data.into())).unwrap();
    let ols = assembler::TimingOls::explicit(&video);
    let mut reference = VvcNaluHeader::new(VvcNaluType::GdrNut);
    reference.nuh_layer_id = video.layer_id(1).unwrap();
    let mut output = VvcNaluHeader::new(VvcNaluType::GdrNut);
    output.nuh_layer_id = video.layer_id(2).unwrap();
    let layers = bit(reference.nuh_layer_id) | bit(output.nuh_layer_id);
    let check = |history: &mut DciProfiles, header, immediate| {
        let n = VvcNalUnit::try_new(header, Bytes::from_static(&[0x40])).unwrap();
        history.check_slice(&ols, &n, true, immediate, Default::default())
    };
    let mut history = DciProfiles::default();
    history.start_cvs(layers, &ols);
    check(&mut history, reference, false).unwrap();
    check(&mut history, output, false).unwrap();
    // The output PU need not occur again in this AU. A GDR with
    // recovery_poc_cnt = 0 now proves a second layer within this CVS.
    assert!(check(&mut history, reference, true).is_err());
    history.start_cvs(layers, &ols);
    check(&mut history, reference, true).unwrap();
}

// Reuse the exact Main 12 single-sublayer PTL (incl. its sub-profile
// count). Only the listed GCI bits differ between DCI alternatives.
fn capability(profiles: &[fn(&mut [u8])]) -> VvcNalUnit {
    let template = sample(|_| {});
    let sps = unescape_ebsp_to_rbsp(template[0].payload());
    let mut bytes = vec![u8::try_from(profiles.len() - 1).unwrap()];
    for change in profiles {
        let mut v = sps.to_vec();
        change(&mut v);
        bytes.extend_from_slice(&v[2..16]);
    }
    bytes.push(0x40);
    VvcNalUnit::try_new(
        VvcNaluHeader::new(VvcNaluType::DciNut),
        rbsp_vec_to_ebsp_bytes(bytes),
    )
    .unwrap()
}

fn ten_bits(s: &mut [u8]) {
    s[4] |= 1;
    s[5] |= 0x40;
}
fn no_trail(s: &mut [u8]) {
    s[5] |= 4;
}
fn no_idr(s: &mut [u8]) {
    s[6] |= 0x40;
}

#[test]
fn dci_general_limits_need_one_real_candidate_per_ols() {
    for (dci, fail) in [
        (capability(&[|s| s[4] |= 1]), false),
        (capability(&[ten_bits]), true),
        (capability(&[ten_bits, no_idr]), true),
        (capability(&[ten_bits, no_trail]), false),
        (
            capability(&[ten_bits, |s| {
                s[2] = 0xfe;
                no_idr(s)
            }]),
            false,
        ),
    ] {
        let mut first = sample(|_| {})[..5].to_vec();
        first.insert(0, dci);
        assert_eq!(physical(first.clone()).err(), fail.then_some(4));
        assert_eq!(VvcAccessUnit::try_new(None, first).is_err(), fail);
    }
}

#[test]
fn dci_general_limits_do_not_switch_candidates_between_pictures() {
    let mut units = sample(|_| {});
    units.insert(0, capability(&[no_idr, no_trail]));
    let mut readers = Readers::default();
    readers.picture(&units[..6], None);
    readers.picture(&units[6..8], Some(0));
}

#[test]
fn dci_general_limits_late_declaration_checks_separate_cvs_requirements() {
    // One 12-bit IDR, followed by a 10-bit CVS with TRAIL. A late
    // max-10-bit PTL needs another PTL covering the earlier 12-bit CVS.
    let idr = sample(|_| {});
    let ten = vtm();
    for (dci, fail) in [
        (capability(&[ten_bits, no_trail]), false),
        (capability(&[ten_bits, no_idr]), true),
        (capability(&[no_trail]), true),
    ] {
        let mut readers = Readers::default();
        readers.picture(&idr[..5], None);
        readers.picture(&ten[..7], None);
        readers.picture(&ten[7..10], None);
        let mut next = ten[10..].to_vec();
        next.insert(1, dci);
        readers.picture(&next, fail.then_some(1));
        if fail {
            readers.picture(&idr[..5], None);
        }
    }
}

fn multilayer(s: &mut [u8]) {
    s[2] = 0x22;
    s[4] |= 0x40;
}

#[test]
fn dci_general_limits_check_retained_layers_before_projection() {
    // The first candidate permits only one layer. The second permits
    // several but excludes a tool or a VCL type used in this group.
    let grouped = first(GROUPED, 13);
    for (dci, raw_error) in [
        (
            capability(&[ten_bits, |s| {
                multilayer(s);
                no_idr(s)
            }]),
            true,
        ),
        (
            capability(&[ten_bits, |s| {
                multilayer(s);
                s[12] |= 4
            }]),
            false,
        ), // ALF
    ] {
        let mut units = grouped.clone();
        units.insert(2, dci.clone());
        assert_eq!(physical(units.clone()).err(), Some(12));
        // An externally delimited AU conveys NAL types but not which
        // SPS is active. The OLS 0 selection would drop the second PU.
        assert_eq!(external_au(&units[3], &units).is_err(), raw_error);
        let mut singletons = first(SEPARATE, 15);
        singletons.insert(2, dci);
        physical(singletons).unwrap();
    }
}

#[test]
fn dci_general_limits_take_each_ols_at_its_own_temporal_cutoff() {
    // OLS 0 can use the single-layer candidate. OLS 1 can use only
    // the no-TRAIL alternative. The sole TRAIL in AU 1 is TID 2.
    for limit in [2u8, 3] {
        let mut units = first(include_bytes!("../../../../../tests/vtm-spatial.vvc"), 17);
        units[2] = edited(&units[2], |v| {
            v[3] = (v[3] & !3) | (limit >> 1);
            v[4] = (v[4] & 0x7f) | (limit << 7);
        });
        units.insert(
            2,
            capability(&[ten_bits, |s| {
                multilayer(s);
                no_trail(s)
            }]),
        );
        let mut reader = VvcAccessUnitSplitter::default();
        for (i, n) in units.into_iter().enumerate() {
            assert_eq!(reader.push(n, i).unwrap().is_some(), i == 15);
        }
        let mut at = None;
        let result = reader.finish_tracked(|&i| at = Some(i), Err, |_| {});
        assert_eq!(result.is_err(), limit == 3, "{:?}", result.err());
        if limit == 3 {
            assert_eq!(at, Some(16));
        }
    }
}

fn no_aps(s: &mut [u8]) {
    s[6] |= 8;
}

#[test]
fn dci_aps_checks_the_original_nal_even_without_any_reference() {
    let mut base = aps_free_idr(false);
    base.insert(0, capability(&[no_aps]));
    Readers::default().picture(&base, None);
    for (index, kind) in [
        (3, VvcNaluType::PrefixApsNut),
        (4, VvcNaluType::SuffixApsNut),
    ] {
        let aps =
            VvcNalUnit::try_new(VvcNaluHeader::new(kind), vtm()[3].payload().clone()).unwrap();
        let mut input = base.clone();
        input.insert(index, aps);
        let mut readers = Readers::default();
        readers.picture(&input, Some(index));
        // Recovery resets both the declaration and the APS observation.
        input.remove(0);
        readers.picture(&input, None);
        let mut late = Readers::default();
        late.picture(&input, None);
        late.picture(&base, Some(0));
    }
    // The inferred OLS has one layer and only TID 0. This prefix
    // belongs to the same PU, but its own TID excludes it from that OLS.
    let higher = VvcNaluHeader {
        nuh_temporal_id_plus1: VvcTemporalIdPlus1::TID1,
        ..vtm()[3].header()
    };
    let mut outside = base.clone();
    outside.insert(
        3,
        VvcNalUnit::try_new(higher, vtm()[3].payload().clone()).unwrap(),
    );
    physical(outside.clone()).unwrap();
    // The selected assembler still requires an already projected AU.
    assert!(matches!(
        VvcAccessUnit::try_new(None, outside.clone()),
        Err(VvcCodecError::InvalidPicture {
            reason: "temporal ID exceeds operating point"
        })
    ));
    let bound = VvcAccessUnit::try_new(None, base.clone()).unwrap();
    let plan = VvcIndependentSubBitstream::for_config(
        bound.config(),
        VvcOperatingPoint::try_new(0, 0).unwrap(),
        outside.iter().map(VvcNalUnit::header),
    )
    .unwrap();
    let kept = plan
        .extract_au(outside.into_iter().map(|n| (n, ())).collect())
        .unwrap();
    assert_eq!(kept.len(), base.len());
    VvcAccessUnit::try_new(None, kept.into_iter().map(|(n, _)| n).collect()).unwrap();
    // An APS that the decoder must discard contributes no evidence.
    let mut ignored = base.clone();
    ignored.insert(3, nal(VvcNaluType::PrefixApsNut, &[0xff, 0x20]));
    Readers::default().picture(&ignored, None);
    // Seeded, unreferenced slots are not in-band APS NAL units.
    let mut seeded = VvcAccessUnitAssembler::try_with_parameter_sets([&vtm()[3]]).unwrap();
    for (i, n) in base.into_iter().enumerate() {
        seeded.push(n, i).unwrap();
    }
    seeded.finish().unwrap().unwrap();
}

#[test]
fn dci_aps_uses_its_own_sublayer_and_stays_in_its_ols() {
    // The raw extractor sees no SPS or PPS binding. Its VPS still
    // proves which OLSs retain the APS. In the layered OLS only the
    // no-APS alternative can cover both VCL layers at once.
    for limit in [2u8, 3] {
        let mut units = first(include_bytes!("../../../../../tests/vtm-spatial.vvc"), 14);
        units[2] = edited(&units[2], |v| {
            v[3] = (v[3] & !3) | (limit >> 1);
            v[4] = (v[4] & 0x7f) | (limit << 7);
        });
        let aps = units[5].clone();
        units.retain(|n| n.header().nal_unit_type != VvcNaluType::PrefixApsNut);
        units.insert(
            2,
            capability(&[ten_bits, |s| {
                multilayer(s);
                no_aps(s)
            }]),
        );
        let check = |test: &[VvcNalUnit]| external_au(&units[3], test).map(|_| ());
        check(&units).unwrap();
        for (layer, fail) in [(0, limit == 3), (1, true)] {
            let header = VvcNaluHeader {
                nuh_layer_id: VvcLayerId::try_from(layer).unwrap(),
                nuh_temporal_id_plus1: VvcTemporalIdPlus1::try_from(3).unwrap(),
                ..aps.header()
            };
            let mut input = units.clone();
            input.insert(
                6,
                VvcNalUnit::try_new(header, aps.payload().clone()).unwrap(),
            );
            let result = check(&input);
            assert_eq!(result.is_err(), fail, "{result:?}");
        }
    }
}

#[test]
fn dci_intra_only_depends_on_the_actual_slice_type() {
    let intra = |s: &mut [u8]| s[4] |= 0x10;
    let input = sample(|_| {});
    for (dci, fail) in [
        (capability(&[intra]), true),
        (capability(&[ten_bits, intra]), true),
        (capability(&[intra, |_| {}]), false),
    ] {
        let mut reader = VvcAccessUnitAssembler::default();
        reader.push(dci, 0).unwrap();
        for (i, n) in input[..7].iter().enumerate() {
            assert_eq!(reader.push(n.clone(), i + 1).unwrap().is_some(), i == 5);
        }
        let mut at = None;
        let verdict = reader.finish_tracked(|&tag| at = Some(tag), Err, |_| {});
        assert_eq!(verdict.is_err(), fail, "{:?}", verdict.err());
        if fail {
            assert_eq!(at, Some(6));
        }
    }
}

#[test]
fn dci_per_ols_full_pps_and_slice_evidence_survives_extraction() {
    let intra = |s: &mut [u8]| {
        multilayer(s);
        s[4] |= 0x10;
    };
    let rectangular = |s: &mut [u8]| {
        multilayer(s);
        s[7] |= 0x40;
    };
    for (count, dci, expected) in [
        (13, capability(&[ten_bits, rectangular]), Some(12)),
        (13, capability(&[rectangular, multilayer]), None),
        (18, capability(&[ten_bits, intra]), Some(15)),
        (18, capability(&[intra, multilayer]), None),
    ] {
        let mut input = first(GROUPED, count);
        input.insert(2, dci);
        let survey: VvcLayerSurvey = input.iter().map(VvcNalUnit::header).collect();
        let mut split = VvcAccessUnitSplitter::default();
        let mut groups = Vec::new();
        for (i, n) in input.into_iter().enumerate() {
            groups.extend(split.push(n, i).unwrap());
        }
        groups.extend(split.finish().unwrap());
        let VvcOlsSelection::Layered(plan) = survey.select_ols(&groups[0], None, None).unwrap()
        else {
            panic!("expected grouped OLS")
        };
        let mut reader = plan.assembler().unwrap();
        for group in groups {
            for (n, tag) in plan.extract_au(group).unwrap() {
                reader.push(n, tag).unwrap();
            }
        }
        let mut at = None;
        let result = reader.finish_tracked(|source| at = Some(*source.original()));
        assert_eq!(
            result.is_err(),
            expected.is_some(),
            "{count}: {:?}",
            result.err()
        );
        if expected.is_some() {
            assert_eq!(at, expected);
            // The failed candidate set and the second layer's PPS
            // must not survive a clean restart without a DCI.
            for (nal, source) in plan
                .extract_au(physical(first(GROUPED, 13)).unwrap())
                .unwrap()
            {
                assert!(reader.push(nal, source).unwrap().is_none());
            }
            assert_eq!(
                reader
                    .finish_access_unit()
                    .unwrap()
                    .unwrap()
                    .pictures()
                    .len(),
                2
            );
        }
    }
}

#[test]
fn dci_pps_evidence_is_checked_in_the_independently_selected_ols() {
    let mut units = first(GROUPED, 13);
    units.insert(
        2,
        capability(&[|s| {
            multilayer(s);
            s[7] |= 0x40;
        }]),
    );
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let source = physical(units).unwrap();
    let plan = survey
        .select(
            &source,
            Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
            None,
        )
        .unwrap();
    let mut reader = plan.assembler().unwrap();
    for (n, tag) in plan.extract_au(source.into_units()).unwrap() {
        assert!(reader.push(n, tag).unwrap().is_none());
    }
    let mut at = None;
    let verdict = reader.finish_tracked(|source| at = Some(*source.original()), Err, |_| {});
    assert!(matches!(
        verdict,
        Err(VvcCodecError::InvalidPicture {
            reason: "no DCI profile covers all constraints of this OLS"
        })
    ));
    assert_eq!(at, Some(7));
}

#[test]
fn dci_alf_references_are_checked_even_when_the_aps_is_out_of_band() {
    let mut input = first(include_bytes!("../../../../../tests/vtm-act-alf.vvc"), 6);
    let aps = input.remove(2);
    assert_eq!(aps.header().nal_unit_type, VvcNaluType::PrefixApsNut);
    for forbidden in [false, true] {
        let mut reader = VvcAccessUnitAssembler::try_with_parameter_sets([&aps]).unwrap();
        let ptl: fn(&mut [u8]) = if forbidden {
            |s| {
                s[2] = 0x42;
                no_aps(s);
            }
        } else {
            |s| s[2] = 0x42
        };
        let dci = capability(&[ptl]);
        let mut units = input.clone();
        units.insert(0, dci);
        // No APS in the PU, no CCALF, LMCS or scaling lists in the SPS.
        physical(units.clone()).unwrap();
        for (i, n) in units.into_iter().enumerate() {
            assert!(reader.push(n, i).unwrap().is_none());
        }
        let mut at = None;
        let result = reader.finish_tracked(|&tag| at = Some(tag), Err, |_| {});
        if forbidden {
            assert!(result.is_err());
            assert_eq!(at, Some(4));
        } else {
            let au = result.unwrap().unwrap();
            let sh = &au.slices()[0];
            assert!(!sh.sh_alf_aps_id_luma.is_empty() || sh.sh_alf_aps_id_chroma.is_some());
        }
    }
}
