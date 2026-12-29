//! H.266 D.5. The BP belongs to the effective OLS and subpictures.
//! Never borrow a layout from a neighbouring NAL, wrapper or CVS.
use super::{
    buffering::{DU, Readers},
    picture_timing::{grouped_context, trace_pt},
    *,
};
use codec_h26x::{SeiData, VvcDecodingUnitInfo, VvcSeiMessages, VvcSeiPayload};

const START: &[u8] = &[130, 4, 0x80, 0x80, 0, 0x40];
const SHORT: &[u8] = &[130, 1, 0x80];

fn message(nal: &VvcNalUnit) -> Vec<u8> {
    let mut raw = wire_codec::ebsp::unescape_ebsp_to_rbsp(nal.payload()).into_owned();
    assert_eq!(raw.pop(), Some(0x80));
    raw
}

fn nested(target: &[u8], payload: &[u8]) -> Vec<u8> {
    [
        &[133, (target.len() + payload.len()) as u8][..],
        target,
        payload,
    ]
    .concat()
}

fn info(sei: &VvcSeiMessages, i: usize) -> &VvcDecodingUnitInfo {
    match &sei.messages[i].data {
        SeiData::Codec(VvcSeiPayload::DecodingUnitInfo(dui)) => dui,
        SeiData::Codec(VvcSeiPayload::ScalableNesting(sn)) => info(&sn.nested, 0),
        _ => panic!("expected a DUI"),
    }
}

#[test]
fn vtm_bound_duis_preserve_the_index_tail_and_input_after_bad_replacements() {
    let source = first(DU, 17);
    let (idr, p) = source.split_at(10);
    let mut split = VvcAccessUnitSplitter::default();
    for picture in [idr, p] {
        for (i, n) in picture.iter().enumerate() {
            assert!(split.push(n.clone(), i).unwrap().is_none());
        }
        let au = split
            .finish_access_unit_tracked(|_| {}, Err)
            .unwrap()
            .unwrap();
        for (idx, unit) in [picture.len() - 6, picture.len() - 3]
            .into_iter()
            .enumerate()
        {
            let VvcSyntax::Sei(original) = picture[unit].syntax() else {
                panic!()
            };
            assert!(info(original, 0).delays.is_none());
            let (sei, tree) = trace_pt(&picture[unit], au.timing(unit).unwrap());
            let du = info(&sei, 0);
            assert_eq!(du.dui_decoding_unit_idx, idx as u32);
            let d = du.delays.as_deref().unwrap();
            assert_eq!(d.removal_delay_increment(0), Some([50, 0][idx]));
            assert_eq!(d.dui_dpb_output_du_delay, (idx == 0).then_some(0));
            let n = tree
                .find_by_path("dui_du_cpb_removal_delay_increment")
                .unwrap();
            assert_eq!(n.span.start, BitPos::new(4, [1, 3][idx]));
            assert_eq!(tree.node_at_bit(n.span.start), BitHit::Node(n.id));
        }
    }
    let mut readers = Readers::default();
    let mut later = p.to_vec();
    later[1] = prefix(0, SHORT.to_vec());
    readers.picture(idr, None);
    readers.picture(&later, Some(1));
    readers.picture(idr, None);
    readers.picture(p, None);
    later.insert(0, prefix(0, vec![0, 1, 0x58]));
    readers.picture(&later, None);
    // A new CVS can also depend on out-of-band timing.
    let mut fresh = idr.to_vec();
    fresh[4] = prefix(0, SHORT.to_vec());
    fresh.remove(2);
    readers.picture(&fresh, None);
}

#[test]
fn a_sibling_bp_between_two_duis_never_supplies_the_wrong_ols() {
    let mut raw = message(&first(DU, 3)[2]);
    let base = prefix(0, nested(&[0xb8], &raw));
    raw[5] |= 4; // DPB in PT. Only the 7-bit increment remains in the DUI.
    let other = prefix(0, raw);
    let du = prefix(0, nested(&[0xb8], START));
    let mut units = first(GROUPED, 13);
    units.splice(6..6, [base, du.clone(), other, du]);
    let physical_au = physical(units.clone()).unwrap();
    for i in [7, 9] {
        let (sei, tree) = trace_pt(&units[i], physical_au.timing(i).unwrap());
        assert_eq!(
            info(&sei, 0)
                .delays
                .as_deref()
                .unwrap()
                .dui_dpb_output_du_delay,
            Some(0)
        );
        assert_eq!(
            tree.find_by_path("dui_dpb_output_du_delay")
                .unwrap()
                .span
                .start,
            BitPos::new(8, 1)
        );
    }
    // Same bytes are short only under the first BP, before any OLS is removed.
    units.remove(7);
    units[8] = prefix(0, nested(&[0xb8], SHORT));
    assert_eq!(physical(units.clone()).err(), Some(8));
    units[8] = prefix(0, SHORT.to_vec());
    assert!(physical(units).is_ok());
}

#[test]
fn unknown_subpicture_layout_never_fills_the_gap_in_a_dui_run() {
    let (map, limits) = grouped_context();
    let raw = message(&first(DU, 3)[2]);
    let first = prefix(0, nested(&[0xb8], &raw));
    let invalid = prefix(0, nested(&[0xfa, 0x60], &[0, 1, 0x58]));
    let mut history = assembler::CvsBuffering::default();
    assembler::AuSei::new(3, 0, false, &map)
        .with_buffering(&mut history, true, limits)
        .observe(&first)
        .unwrap();
    let mut au =
        assembler::AuSei::new(3, 0, false, &map).with_buffering(&mut history, false, limits);
    au.observe(&invalid).unwrap();
    let body = [0xfae0u16, 0xfa60, 0xfae0]
        .into_iter()
        .flat_map(|id| nested(&id.to_be_bytes(), START))
        .collect();
    let nal = prefix(0, body);
    let (sei, _) = trace_pt(&nal, &au.observe(&nal).unwrap().unwrap());
    for i in 0..3 {
        assert_eq!(info(&sei, i).delays.is_some(), i != 1);
    }
}

#[test]
fn omitted_duis_are_checked_even_with_many_identical_pts() {
    let (map, limits) = grouped_context();
    let bp = first(DU, 3).pop().unwrap();
    for (du, bad) in [(START, false), (SHORT, true)] {
        let mut body = [1, 4, 0, 0, 0, 0x20].repeat(4096);
        body.extend_from_slice(du);
        let nal = prefix(0, body);
        let VvcSyntax::Sei(sei) = nal.syntax() else {
            panic!()
        };
        assert!(sei.omitted_messages > 0);
        let mut history = assembler::CvsBuffering::default();
        let mut au =
            assembler::AuSei::new(3, 3, false, &map).with_buffering(&mut history, true, limits);
        au.observe(&bp).unwrap();
        let context = au.observe(&nal);
        assert_eq!(context.is_err(), bad, "{context:?}");
        if !bad {
            assert!(context.unwrap().unwrap().retained_heap_bytes() < 128);
        }
    }
}

#[test]
fn promoted_dui_uses_the_rewritten_ebsp_for_the_same_delay() {
    let mut units = first(GROUPED, 13);
    let bp = message(&first(DU, 3)[2]);
    units.insert(6, prefix(0, nested(&[0xb8], &bp)));
    units.insert(7, prefix(0, nested(&[0xb8], START)));
    let source = physical(units.clone()).unwrap();
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let plan = survey
        .select(
            &source,
            Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
            None,
        )
        .unwrap();
    let (original, tree) = trace_pt(&units[7], source.timing(7).unwrap());
    let at = |tree: &wire_codec::SyntaxTree| {
        tree.find_by_path("dui_du_cpb_removal_delay_increment")
            .unwrap()
            .span
            .start
    };
    assert_eq!(at(&tree), BitPos::new(7, 1));
    let mut reader = VvcAccessUnitAssembler::default();
    for (n, t) in plan.extract_au(source.into_units()).unwrap() {
        assert!(reader.push(n, t).unwrap().is_none());
    }
    let projected = reader.finish().unwrap().unwrap();
    let (index, (promoted, _)) = projected
        .units()
        .iter()
        .enumerate()
        .find(|(_, (_, t))| matches!(t, VvcExtractionSource::Promoted(7, origins) if origins.original_byte(2) == Some(5)))
        .unwrap();
    let (sei, tree) = trace_pt(promoted, projected.timing(index).unwrap());
    assert_eq!(at(&tree), BitPos::new(4, 1));
    assert_eq!(info(&sei, 0), info(&original, 0));
}

#[test]
fn local_bp_expansion_charges_every_dui_copy_including_the_exact_limit() {
    use wire_codec::{BitWrite, MsbBitWriter};
    let (map, limits) = grouped_context();
    // One whole scope plus 255 active local overrides. No external
    // geometry is supplied to this direct test of the AU timing index.
    let mut sn = MsbBitWriter::new();
    sn.write_bits(4, 15).unwrap(); // OLS 0, explicit subpicture IDs
    sn.write_ue(254).unwrap();
    sn.write_ue(7).unwrap();
    for id in 0..255 {
        sn.write_bits(8, id).unwrap();
    }
    sn.write_ue(0).unwrap();
    let mut body = sn.into_vec();
    let stream = first(DU, 7);
    body.extend(message(&stream[2]));
    let len = body.len();
    assert!((255..510).contains(&len));
    let period = prefix(0, [&[133, 255, (len - 255) as u8][..], &body].concat());
    let units: Vec<_> = (0..=64)
        .map(|idx| {
            let mut b = MsbBitWriter::new();
            b.write_ue(idx).unwrap();
            b.write_bits(7, 0).unwrap();
            b.write_bit(true);
            b.write_bits(16, 0).unwrap();
            if !b.bits_written().is_multiple_of(8) {
                b.write_bit(true);
            }
            let payload = b.into_vec();
            let message = [&[130, payload.len() as u8][..], &payload].concat();
            prefix(0, message.repeat(if idx == 64 { 1 } else { 4 }))
        })
        .collect();
    let mut history = assembler::CvsBuffering::default();
    assembler::AuSei::new(1, 0, false, &map)
        .with_buffering(&mut history, true, limits)
        .observe(&period)
        .unwrap();
    let mut au =
        assembler::AuSei::new(1, 0, false, &map).with_buffering(&mut history, false, limits);
    for unit in &units[..64] {
        assert!(au.observe(unit).unwrap().is_none()); // the whole layout is unknown
        au.observe_vcl(stream[6].header(), false);
    }
    let max = VvcSeiMessages::MAX_LAYER_TARGETS;
    assert_eq!(max, 64 * 4 * 256);
    assert!(
        matches!(au.observe(&units[64]),Err(VvcCodecError::Wire(wire_codec::WireCodecError::LengthOverflow{value,max:limit})) if value>max &&limit==max)
    );
}

fn dui(index: u64, increment: u64, delay: Option<u64>) -> Vec<u8> {
    use wire_codec::{BitWrite, MsbBitWriter};
    let mut b = MsbBitWriter::new();
    b.write_ue(index).unwrap();
    b.write_bits(7, increment).unwrap();
    b.write_bit(delay.is_some());
    if let Some(d) = delay {
        b.write_bits(16, d).unwrap();
    }
    if !b.bits_written().is_multiple_of(8) {
        b.write_bit(true);
    }
    let body = b.into_vec();
    [&[130, body.len() as u8][..], &body].concat()
}

#[test]
fn output_delay_is_au_local_and_the_proven_last_increment_is_zero() {
    let stream = first(DU, 17);
    let (idr, p) = stream.split_at(10);
    assert_eq!(message(&idr[4]), dui(0, 50, Some(0)));
    assert_eq!(message(&idr[7]), dui(1, 0, None));
    // VTM's optional decoder path does not reject the two contradictory
    // cases. These are D.5.2 requirements, independent of picture hashes.
    for (first_delay, last_delay, increment, bad) in [
        (Some(0), Some(1), 0, true),
        (Some(0), Some(0), 1, true),
        (Some(0), Some(0), 0, false),
        (None, Some(7), 0, false),
        (Some(7), None, 0, false),
        (None, None, 0, false), // C.1 permits external timing
    ] {
        let mut readers = Readers::default();
        let mut next = p.to_vec();
        next[1] = prefix(0, dui(0, 50, first_delay));
        next[4] = prefix(0, dui(1, increment, last_delay));
        readers.picture(idr, None);
        readers.picture(&next, bad.then_some(4));
        readers.picture(idr, None);
        readers.picture(p, None);
        let mut first = idr.to_vec();
        first[4] = next[1].clone();
        first[7] = next[4].clone();
        readers.picture(&first, bad.then_some(7));
        first.remove(3); // no PT in-band
        readers.picture(&first, bad.then_some(6));
    }
    let mut duplicate = idr.to_vec();
    // This can still be DU 0 with externally declared DU 1 after the copy.
    // Seeing only one more VCL in-band does not prove the last DU index.
    duplicate[7] = duplicate[4].clone();
    Readers::default().picture(&duplicate, None);
}

#[test]
fn a_known_bp_with_no_dui_syntax_differs_from_no_in_band_period() {
    let mut units = first(DU, 10);
    units.remove(3);
    units[2] = edited(&units[2], |body| body[5] |= 12); // both DU fields in PT
    Readers::default().picture(&units, Some(3));
    units.remove(2);
    Readers::default().picture(&units, None);
    let mut grouped = first(GROUPED, 13);
    grouped.insert(6, prefix(0, vec![0, 4, 0x80, 0, 0, 0xc8])); // no DU HRD parameters
    grouped.insert(7, prefix(0, START.to_vec()));
    assert_eq!(physical(grouped).err(), Some(7));
}

#[test]
fn vcl_bound_uses_only_the_layers_present_in_the_target_au() {
    use wire_codec::{BitRead, BitWrite, MsbBitWriter, RbspBitReader};
    let stream = first(GROUPED, 18);
    // GROUPED alone has only one CTU per picture. Replace its independent
    // base PU with a four-CTU, single-slice picture (also 4:2:0 Main 10).
    // trace_headers gives the IDR RPL flag at NAL bit 230 and the SPS
    // stop bit at 884. VPS ID 1 adds a disabled inter-layer prediction
    // flag before the IDR RPL flag, with no change to the VCL bytes.
    let mut lower = first(include_bytes!("../../../../tests/vtm-mts-wpp.vvc"), 6);
    let mut r = RbspBitReader::new(lower[0].payload());
    let mut w = MsbBitWriter::new();
    assert_eq!(r.read_bits(8).unwrap(), 0);
    w.write_bits(8, 1).unwrap();
    for bit in 24..884 {
        if bit == 230 {
            w.write_bit(false);
        }
        w.write_bit(r.read_bit().unwrap());
    }
    assert!(r.read_bit().unwrap());
    w.write_rbsp_trailing_bits();
    lower[0] = VvcNalUnit::try_new(lower[0].header(), w.into_ebsp_bytes()).unwrap();
    let mut idr = stream[..3].to_vec();
    // Match both PTLs and the grouped OLS's DPB to the larger base
    // picture. The two level fields begin at NAL bits 72 and 104,
    // followed by the DPB dimensions at bit 144. VTM checks all four
    // decoded-picture hashes with both DUIs in the two-layer case.
    let mut r = RbspBitReader::new(stream[2].payload());
    let mut w = MsbBitWriter::new();
    for width in [56, 24] {
        w.write_bits(width, r.read_bits(width).unwrap()).unwrap();
        assert_eq!(r.read_bits(8).unwrap(), 51);
        w.write_bits(8, 64).unwrap();
    }
    w.write_bits(32, r.read_bits(32).unwrap()).unwrap();
    for _ in 0..2 {
        assert_eq!(r.read_ue().unwrap(), 64);
        w.write_ue(128).unwrap();
    }
    w.write_bits(7, r.read_bits(7).unwrap()).unwrap();
    assert!(r.read_bit().unwrap());
    w.write_rbsp_trailing_bits();
    idr[2] = VvcNalUnit::try_new(stream[2].header(), w.into_ebsp_bytes()).unwrap();
    idr.extend_from_slice(&lower[..2]);
    idr.push(first(DU, 3)[2].clone());
    idr.extend_from_slice(&lower[2..4]);
    idr.extend_from_slice(&stream[8..13]);
    for (base, upper, increment, bad) in [
        (true, true, 50, false),
        (true, false, 50, true),
        (false, true, 50, true),
        (true, false, 0, false),
        (false, true, 0, false),
    ] {
        let mut split = VvcAccessUnitSplitter::default();
        for (i, nal) in idr.iter().enumerate() {
            assert!(split.push(nal.clone(), i).unwrap().is_none());
        }
        let first = split
            .finish_access_unit_tracked(|_| {}, Err)
            .unwrap()
            .unwrap();
        assert!(first.starts_cvs());
        let layer = u8::from(!base);
        let mut next = vec![prefix(layer, dui(0, increment, Some(0)))];
        if base {
            next.extend_from_slice(&lower[4..6]);
        }
        if base && upper {
            next.push(prefix(1, dui(1, 0, None)));
        }
        if upper {
            next.extend_from_slice(&stream[16..18]);
        }
        for (i, nal) in next.into_iter().enumerate() {
            assert!(split.push(nal, i).unwrap().is_none());
        }
        let mut at = None;
        let result = split.finish_access_unit_tracked(|&id| at = Some(id), Err);
        assert_eq!(
            result.is_err(),
            bad,
            "{base} {upper} {:?}",
            result.as_ref().err()
        );
        if let Err(error) = result {
            assert!(
                matches!(
                    error,
                    VvcCodecError::InvalidPicture {
                        reason: "nonzero removal increment for the last DU"
                    }
                ),
                "{error:?}"
            );
            assert_eq!(at, Some(0));
        }
    }
}

#[test]
fn intersecting_subpictures_compare_explicit_outputs_only_within_the_same_ols() {
    let (map, limits) = grouped_context();
    let stream = first(DU, 7);
    let bp0 = prefix(0, nested(&[0xb8], &message(&stream[2])));
    let bp1 = stream[2].clone();
    let first = prefix(0, nested(&[0xfa, 0x60], &dui(0, 1, Some(4))));
    for (selector, bad) in [
        (&[0xfa, 0x60][..], true),  // same subpicture
        (&[0xfa, 0xe0][..], false), // disjoint
        (&[0xb8][..], true),        // whole OLS 0
        (&[][..], false),           // direct timing for OLS 1
    ] {
        let next = dui(1, 0, Some(5));
        let second = prefix(
            0,
            if selector.is_empty() {
                next
            } else {
                nested(selector, &next)
            },
        );
        let mut history = assembler::CvsBuffering::default();
        let mut au =
            assembler::AuSei::new(3, 0, false, &map).with_buffering(&mut history, true, limits);
        au.observe(&bp0).unwrap();
        au.observe(&bp1).unwrap();
        au.observe(&first).unwrap();
        au.observe_vcl(stream[6].header(), false);
        let result = au.observe(&second);
        assert_eq!(result.is_err(), bad, "{selector:?} {result:?}");
    }
}
