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
        .find(|(_, (_, t))| *t == VvcExtractionSource::Rewritten(7))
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
