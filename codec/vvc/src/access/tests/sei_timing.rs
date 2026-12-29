//! H.266 D.2.2 order and content checks, independent of HRD syntax
//! interpretation. The short payloads stand for opaque RBSP content.
use super::*;
use crate::VvcNaluType::PrefixSeiNut;

const GROUPED: &[u8] = include_bytes!("../../../tests/vtm-grouped.vvc");
const SEPARATE: &[u8] = include_bytes!("../../../tests/vtm-ols.vvc");

fn first(data: &'static [u8], count: usize) -> Vec<VvcNalUnit> {
    VvcAnnexB::decode_exact(Bytes::from_static(data))
        .unwrap()
        .units()[..count]
        .iter()
        .map(|u| u.nal.clone())
        .collect()
}
fn prefix(layer: u8, mut body: Vec<u8>) -> VvcNalUnit {
    body.push(0x80);
    let mut header = VvcNaluHeader::new(PrefixSeiNut);
    header.nuh_layer_id = VvcLayerId::try_from(layer).unwrap();
    VvcNalUnit::try_new(header, wire_codec::ebsp::rbsp_vec_to_ebsp_bytes(body)).unwrap()
}

fn physical(units: Vec<VvcNalUnit>) -> Result<VvcPhysicalAccessUnit<usize>, usize> {
    let mut reader = VvcAccessUnitSplitter::default();
    let mut at = None;
    for (i, nal) in units.into_iter().enumerate() {
        let seen = reader.push_tracked(nal, i, |&id| at = Some(id), Err, |_| {});
        assert!(seen.map_err(|_| at.unwrap_or(i))?.is_none());
    }
    let result = reader.finish_tracked(|&id| at = Some(id), Err, |_| {});
    Ok(result.map_err(|_| at.unwrap())?.unwrap())
}

#[test]
fn direct_timing_order_and_content_use_all_nals_in_the_au() {
    let check = |a, b| {
        let mut units = vtm()[..7].to_vec();
        units.insert(5, prefix(0, a));
        units.insert(6, prefix(0, b));
        let result = VvcAccessUnit::try_new(None, units.clone());
        assert_eq!(physical(units).err(), result.is_err().then_some(6));
        result.is_ok()
    };
    for (a, b) in [(203, 0), (0, 1), (0, 130), (1, 130)] {
        assert!(check(vec![a, 1, 0x58], vec![b, 1, 0x59]));
        assert!(!check(vec![b, 1, 0x59], vec![a, 1, 0x58]));
    }
    // No ordering edge exists between SLI and PT or DUI without BP.
    for a in [1, 130] {
        assert!(check(vec![a, 1, 0x59], vec![203, 1, 0x58]));
    }
    for kind in [203, 0, 1] {
        assert!(check(
            vec![kind, 4, 0, 0, 1, 0x58],
            vec![kind, 4, 0, 0, 1, 0x58]
        ));
        assert!(!check(
            vec![kind, 4, 0, 0, 1, 0x58],
            vec![kind, 4, 0, 0, 1, 0x59]
        ));
    }
    // DUI payload equality depends on DU membership, not only the AU.
    assert!(check(vec![130, 1, 0x80], vec![130, 1, 0x40]));
}

#[test]
fn wrappers_are_checked_before_projection_and_across_picture_units() {
    // OLS 0 has layer 0. OLS 1 has both layers in the grouped CVS.
    let both = |kind, x| prefix(0, vec![133, 4, 0x97, kind, 1, x]);
    let base = |kind, x| prefix(0, vec![133, 4, 0xb8, kind, 1, x]);
    let direct = |kind, x| prefix(1, vec![kind, 1, x]);
    let check = |a, b| {
        let mut units = first(GROUPED, 13);
        units.insert(11, b);
        units.insert(6, a);
        physical(units).err()
    };
    assert_eq!(check(base(1, 0x58), direct(1, 0x59)), None);
    assert_eq!(check(both(1, 0x58), direct(1, 0x58)), None);
    assert_eq!(check(both(1, 0x58), direct(1, 0x59)), Some(12));
    assert_eq!(check(base(1, 0x58), direct(0, 0x59)), None);
    assert_eq!(check(both(1, 0x58), direct(0, 0x59)), Some(12));
    assert_eq!(check(both(130, 0x80), direct(1, 0x59)), Some(12));
    let wrong = prefix(1, vec![133, 4, 0x97, 1, 1, 0x58]);
    assert_eq!(check(base(1, 0x58), wrong), Some(12));
    let mut units = first(SEPARATE, 15);
    units.insert(7, direct(1, 0x59)); // no OLS includes layers 0 and 3
    assert_eq!(physical(units).err(), Some(7));
}

fn explicit(equivalent: bool) -> assembler::TimingOls {
    // FFmpeg trace_headers locates vps_max_tid_il_ref_pics_plus1[2][1]
    // at NAL bits 59..62. Raising 010 to 011 makes OLSs 2 and 3
    // equivalent, despite different output flags, DPB and PTL.
    let mut bytes = video::EXPLICIT.to_vec();
    if equivalent {
        bytes[(61 - 16) / 8] ^= 0x04;
    }
    let video = VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(bytes.into())).unwrap();
    let sets = &video.output_layer_sets;
    assert_eq!(
        sets[2].sublayers,
        [Some(1), Some(if equivalent { 3 } else { 2 }), Some(3)]
    );
    assert_eq!(sets[3].sublayers, [Some(1), Some(3), Some(3)]);
    assert_ne!(
        sets[2].vps_ols_output_layer_flag,
        sets[3].vps_ols_output_layer_flag
    );
    assembler::TimingOls::explicit(&video)
}

fn compare(
    map: &assembler::TimingOls,
    common: bool,
    first: &VvcNalUnit,
    second: &VvcNalUnit,
) -> VvcCodecResult<()> {
    let layers = (1 << 0) | (1 << 3) | (1 << 5);
    let mut au = assembler::AuSei::new(layers, layers, common, map);
    au.observe(first)?;
    au.observe(second)
}

#[test]
fn content_class_compares_sublayer_counts_but_order_is_per_ols() {
    // First wrapper selects OLS 2. The second selects 0 and 3 by
    // delta-minus-one codes 0 and 2 (the first index cannot be 3).
    let a = |kind, x| prefix(0, vec![133, 4, 0xae, kind, 1, x]);
    let b = |kind, x| prefix(0, vec![133, 5, 0x95, 0xc0, kind, 1, x]);
    for equivalent in [false, true] {
        let map = explicit(equivalent);
        for kind in [203, 0, 1] {
            assert!(compare(&map, false, &a(kind, 0x59), &b(kind, 0x59)).is_ok());
            assert_eq!(
                compare(&map, false, &a(kind, 0x58), &b(kind, 0x59)).is_err(),
                equivalent
            );
        }
        assert!(compare(&map, false, &a(1, 0x58), &b(0, 0x59)).is_ok());
        // A direct PT applies to both full-layer OLSs even when their
        // sublayer counts differ, and to OLS 0 only with common PT.
        let pt = prefix(0, vec![1, 1, 0x58]);
        assert!(compare(&map, false, &pt, &a(0, 0x59)).is_err());
        let bp = prefix(0, vec![133, 4, 0xb8, 0, 1, 0x59]);
        assert!(compare(&map, false, &pt, &bp).is_ok());
        assert!(compare(&map, true, &pt, &bp).is_err());
    }
}

#[test]
fn selected_plan_checks_the_source_cvs_before_dropping_disallowed_layers() {
    for (stream, n) in [(GROUPED, 13), (SEPARATE, 15)] {
        let mut units = first(stream, n);
        let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
        let intact = physical(units.clone()).unwrap();
        let plan = survey
            .select(
                &intact,
                Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
                None,
            )
            .unwrap();
        if n == 13 {
            // OLSs 0 and 1 receive BP, and the second PU carries an
            // incompatible BP for OLS 1. Step 9 would drop the direct BP.
            units.insert(11, prefix(1, vec![0, 1, 0x59]));
            units.insert(6, prefix(0, vec![133, 4, 0x97, 0, 1, 0x58]));
        } else {
            // The active VPS has no OLS for both layers in this CVS.
            units.insert(7, prefix(0, vec![0, 1, 0x59]));
        }
        assert!(
            plan.extract_au(units.into_iter().zip(0..).collect())
                .is_err()
        );
        assert!(plan.extract_au(intact.into_units()).is_ok());
    }
}

#[test]
fn expanded_work_is_charged_once_per_payload_and_ols_across_nals() {
    use codec_h26x::VvcSeiMessages;
    use wire_codec::WireCodecError;
    let map = explicit(false);
    // Two OLSs, 64 equal PT declarations. Exercise the AU work budget
    // independently of the separate restriction on copies per PU.
    let mut raw = vec![133, 195, 0x96, 0x04, 0];
    raw.extend([1, 1, 0x58].repeat(64));
    let batch = prefix(0, raw);
    let extra = prefix(0, vec![133, 4, 0xb8, 1, 1, 0x58]);
    let mut au = assembler::AuSei::new(1, 1, false, &map);
    let limit = VvcSeiMessages::MAX_LAYER_TARGETS;
    for _ in 0..limit / (2 * 64) {
        au.observe(&batch).unwrap();
    }
    assert!(matches!(
        au.observe(&extra),
        Err(VvcCodecError::Wire(WireCodecError::LengthOverflow { value, max }))
            if max == limit && value == max + 1
    ));
}

#[test]
fn ols_order_and_content_require_an_intersection_of_subpicture_targets() {
    let map = explicit(true);
    let layers = 1 | 1 << 3 | 1 << 5;
    let sub = |selector: u16, kind, value| {
        let [a, b] = selector.to_be_bytes();
        prefix(0, vec![133, 5, a, b, kind, 1, value])
    };
    let pt_a = sub(0xee98, 1, 0x58); // OLS 2, ID 1
    let pt_b = sub(0xd5d7, 1, 0x59); // OLSs 0 and 3, ID 3
    let pt_overlap = sub(0xd5d3, 1, 0x59); // OLSs 0 and 3, ID 1
    let bp_b = sub(0xeeb8, 0, 0x59); // OLS 2, ID 3
    let all = prefix(0, vec![133, 4, 0xae, 0, 1, 0x59]); // OLS 2, all
    let direct = prefix(0, vec![1, 1, 0x59]);
    let check = |single: u64, first: &VvcNalUnit, second: &VvcNalUnit| {
        let mut au = assembler::AuSei::new(layers, single, false, &map);
        au.observe(first).unwrap();
        au.observe(second)
    };
    // No singleton evidence (including an unknown SPS) is insufficient
    // to prove overlap between disjoint IDs. Equal classes still agree
    // wherever targets intersect. Order is local to each OLS.
    assert!(check(0, &pt_a, &pt_b).is_ok());
    assert!(check(0, &pt_a, &bp_b).is_ok());
    assert!(check(0, &pt_a, &pt_overlap).is_err());
    assert!(check(0, &pt_a, &all).is_err());
    assert!(check(0, &all, &pt_a).is_ok());
    assert!(check(0, &pt_a, &direct).is_err());
    assert!(check(0, &direct, &pt_a).is_err());
    // D.6.2. A proven single-subpicture layer in the selected OLS
    // belongs to both targeted sets. A layer outside the OLS does not.
    assert!(check(1 << 5, &pt_a, &pt_b).is_err());
    assert!(check(1 << 5, &pt_a, &bp_b).is_err());
    let first = sub(0xfa60, 1, 0x58); // OLS 0, ID 1
    let second = sub(0xfae0, 1, 0x59); // OLS 0, ID 3
    assert!(check(1 << 5, &first, &second).is_ok());
    assert!(check(1, &first, &second).is_err());
    let both = sub(0xf49e, 1, 0x59); // OLS 0, IDs 1 and 3
    assert!(check(0, &first, &both).is_err());
    assert!(check(0, &second, &both).is_ok());
}
