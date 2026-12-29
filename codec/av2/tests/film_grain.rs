//! AV2 v1.0.0 §§5.14, 5.18.10, 6.13, 6.17.10, 7.3.8 and 7.4.4.
//! Independent field vectors and one modified SVT key picture decoded by AVM.
use bytes::Bytes;
use codec_av2::{
    assembly::{Av2AssemblyError as Problem, Av2RandomAccess, Av2TemporalAssembler},
    errors::{Av2CodecError, Av2CodecResult},
    film_grain::{Av2FilmGrainBlockSize as Block, Av2FilmGrainModel, MAX_FILM_GRAIN},
    obu::{Av2Obu, Av2ObuHeader, Av2ObuStream, Av2ObuType as Kind},
    seq::Av2ChromaFormat,
};
use wire_codec::{
    BitHit, BitPos, BitRead, BitWrite, MsbBitReader, MsbBitWriter, NodeStatus, SyntaxTree,
    SyntaxValue, WireDecode, WireEncode, WireInspect,
};

const IVF: &[u8] = include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf");
// Slot 1 has no scaling points. Slot 7 has three independent curves, lag 1,
// 5/6/8-bit AR coefficients, overlapping 32x32 blocks and restricted range.
const TWO: &[u8] = &[
    0x24, 0x5c, 0x82, 0x80, 0, 0, 0x0d, 0x56, 0x1a, 0x82, 0x7f, 0x93, 0x01, 0x2e, 0xa1, 0x0d, 0xcd,
    0x01, 0xf8, 0x39, 0x03, 0xf8, 0x01, 0x7b, 0, 0xff, 0x80, 0x02, 0x7f, 0xec, 0x6b, 0xbf, 0xf8,
    0x48, 0x54, 0x07, 0xe0,
];
// Slot 5. Chroma uses the luma curve (0, 40) to (255, 40). Zero lag.
const ACTIVE: &[u8] = &[
    0x0b, 0x5c, 0x20, 0xcb, 0xa0, 0x14, 0x7f, 0xd0, 1, 2, 1, 0x60,
];
const CI: &[u8] = &[3, 0x60, 0x60, 0x34];

fn obu(raw: &[u8]) -> Av2Obu {
    Av2Obu::decode_exact(raw).unwrap()
}

fn empty(id: u8) -> Av2Obu {
    obu(&[6, 0x5c, 1 << id, 0x80, 0, 0, 0x40])
}

fn partition(tree: &SyntaxTree, bytes: usize) {
    assert!(!tree.output_budget_exhausted);
    assert!(tree.diagnostics.is_empty());
    assert_eq!(tree.root().unwrap().span.byte_range(), 0..bytes);
    for node in &tree.nodes {
        assert_eq!(node.status, NodeStatus::Ok, "{}", node.name());
        let mut next = node.span.start;
        for child in tree
            .nodes
            .iter()
            .filter(|c| c.parent == Some(node.id) && c.span.effective_bits != 0)
        {
            assert_eq!(child.span.start, next, "{}", child.name());
            assert!(child.span.end.to_wire_bits() <= node.span.end.to_wire_bits());
            next = child.span.end;
        }
        if next != node.span.start {
            assert_eq!(next, node.span.end, "{}", node.name());
        }
    }
}

#[test]
fn sparse_models_preserve_the_slots_raw_increments_signed_taps_and_bit_ranges() {
    use SyntaxValue::{Bool, Int, UInt};
    let bytes = Bytes::from([TWO, ACTIVE].concat());
    let (plain, tail) = Av2Obu::decode_prefix(bytes.clone()).unwrap();
    let (report, rest) = Av2Obu::inspect_prefix(bytes.clone());
    assert_eq!(tail, rest);
    assert_eq!(rest.as_ref(), ACTIVE);
    assert_eq!(plain, report.parsed.unwrap());
    assert_eq!(plain.encode_to_vec().unwrap(), TWO);
    assert_eq!(plain.payload().as_ptr(), bytes[2..].as_ptr());
    let grain = plain.film_grain().unwrap();
    assert_eq!(grain.fgm_update_flags(), 0x82);
    assert_eq!(grain.fgm_chroma_idc, Av2ChromaFormat::Yuv420);
    assert_eq!(grain.models().map(|(i, _)| i).collect::<Vec<_>>(), [1, 7]);
    for id in [0, 2, 6, 8, u8::MAX] {
        assert!(grain.model(id).is_none());
    }
    let first = grain.model(1).unwrap();
    assert!(first.y_curve.is_none() && first.cb_curve.is_none() && first.cr_curve.is_none());
    assert_eq!(first.bits_per_ar_coeff_y_minus_5, None);
    assert!(!first.clip_to_restricted_range && !first.fg_mc_identity);
    assert_eq!(first.film_grain_block_size, Block::Block16);
    let m = grain.model(7).unwrap();
    let y = m.y_curve.as_ref().unwrap();
    assert_eq!(
        (
            y.point_value_increment_bits_minus_1,
            y.point_scaling_bits_minus_5
        ),
        (2, 2)
    );
    assert_eq!(
        y.points
            .iter()
            .map(|p| (p.value, p.scaling))
            .collect::<Vec<_>>(),
        [(5, 67), (7, 65), (8, 127)]
    );
    assert_eq!(m.cb_curve.as_ref().unwrap().points[1].value, 7);
    assert_eq!(m.cr_curve.as_ref().unwrap().points[0].scaling, 28);
    assert_eq!((m.grain_scaling_minus_8, m.ar_coeff_lag), (3, 1));
    assert_eq!(
        (
            m.bits_per_ar_coeff_y_minus_5,
            m.bits_per_ar_coeff_cb_minus_5,
            m.bits_per_ar_coeff_cr_minus_5
        ),
        (Some(0), Some(1), Some(3))
    );
    assert_eq!(&*m.ar_coeffs_y, &[-16, 15, 0, -2]);
    assert_eq!(&*m.ar_coeffs_cb, &[-32, 31, 0, -31, -2]);
    assert_eq!(&*m.ar_coeffs_cr, &[-128, 127, 0, -126, -1]);
    assert_eq!((m.ar_coeff_shift_minus_6, m.grain_scale_shift), (3, 2));
    assert_eq!(
        (m.cb_mult, m.cb_luma_mult, m.cb_offset),
        (Some(198), Some(187), Some(511))
    );
    assert_eq!(
        (m.cr_mult, m.cr_luma_mult, m.cr_offset),
        (Some(9), Some(10), Some(257))
    );
    assert!(m.overlap_flag && m.clip_to_restricted_range && m.fg_mc_identity);
    assert_eq!(m.film_grain_block_size, Block::Block32);

    let tree = report.tree;
    partition(&tree, TWO.len());
    let path = |suffix: &str| format!("open_bitstream_unit.film_grain_obu.{suffix}");
    assert!(tree.find_by_path(&path("film_grain_model[0]")).is_none());
    assert!(
        tree.find_by_path(&path("film_grain_model[1].fg_mc_identity"))
            .is_none()
    );
    assert!(tree.find_by_path(&path("obu_extension_flag")).is_none());
    for (suffix, start, end, value) in [
        ("fgm_update_flags", 16, 24, UInt(130)),
        ("fgm_chroma_idc", 24, 25, UInt(0)),
        (
            "film_grain_model[1].chroma_scaling_from_luma",
            25,
            26,
            Bool(false),
        ),
        (
            "film_grain_model[1].film_grain_block_size",
            48,
            49,
            Bool(false),
        ),
        (
            "film_grain_model[7].chroma_scaling_from_luma",
            49,
            50,
            Bool(false),
        ),
        ("film_grain_model[7].num_y_points", 50, 54, UInt(3)),
        (
            "film_grain_model[7].y_curve.point_value_increment_bits_minus_1",
            54,
            57,
            UInt(2),
        ),
        (
            "film_grain_model[7].y_curve.point_y[1].point_y_value",
            69,
            72,
            UInt(2),
        ),
        (
            "film_grain_model[7].y_curve.point_y[1].sample",
            72,
            72,
            UInt(7),
        ),
        (
            "film_grain_model[7].y_curve.point_y[2].point_y_scaling",
            82,
            89,
            UInt(127),
        ),
        (
            "film_grain_model[7].cb_curve.point_cb[1].point_cb_value",
            107,
            111,
            UInt(7),
        ),
        (
            "film_grain_model[7].cr_curve.point_cr[0].point_cr_scaling",
            126,
            132,
            UInt(28),
        ),
        ("film_grain_model[7].ar_coeff_lag", 134, 136, UInt(1)),
        (
            "film_grain_model[7].y_coefficient[0].ar_coeffs_y",
            138,
            143,
            UInt(0),
        ),
        (
            "film_grain_model[7].y_coefficient[0].coefficient",
            143,
            143,
            Int(-16),
        ),
        (
            "film_grain_model[7].cb_coefficient[4].ar_coeffs_cb",
            184,
            190,
            UInt(30),
        ),
        (
            "film_grain_model[7].cr_coefficient[1].ar_coeffs_cr",
            200,
            208,
            UInt(255),
        ),
        ("film_grain_model[7].cb_offset", 252, 261, UInt(511)),
        ("film_grain_model[7].cr_offset", 277, 286, UInt(257)),
        ("film_grain_model[7].fg_mc_identity", 288, 289, Bool(true)),
        (
            "film_grain_model[7].film_grain_block_size",
            289,
            290,
            Bool(true),
        ),
        ("trailing_one_bit", 290, 291, Bool(true)),
    ] {
        let field = tree
            .find_by_path(&path(suffix))
            .unwrap_or_else(|| panic!("missing {suffix}"));
        assert_eq!(field.value, value, "{suffix}");
        assert_eq!(
            field.span.start,
            BitPos::from_total_bits(0, start),
            "{suffix}"
        );
        assert_eq!(field.span.end, BitPos::from_total_bits(0, end), "{suffix}");
        for bit in start..end {
            assert_eq!(
                tree.node_at_bit(BitPos::from_total_bits(0, bit)),
                BitHit::Node(field.id),
                "{suffix}"
            );
        }
    }
    let field = tree
        .find_by_path(&path("film_grain_model[7].cr_offset"))
        .unwrap();
    assert_eq!(&bytes[field.span.byte_range()], &[0x54, 0x07]);
    let padded = [&[0xa5, 0][..], &TWO[1..], &[0]].concat();
    let extended = obu(&padded);
    assert_eq!(extended.film_grain(), Some(grain));
    assert_eq!(extended.encode_to_vec().unwrap(), padded);
    partition(&Av2Obu::inspect_slice(&padded).tree, padded.len());
}

#[test]
fn inferred_chroma_and_empty_neighbourhoods_omit_only_their_conditional_fields() {
    let active = obu(ACTIVE);
    let m = active.film_grain().unwrap().model(5).unwrap();
    assert!(m.chroma_scaling_from_luma);
    assert_eq!(m.y_curve.as_ref().unwrap().points[1].value, 255);
    assert!(m.cb_curve.is_none() && m.cr_curve.is_none());
    assert_eq!(m.bits_per_ar_coeff_y_minus_5, Some(0));
    assert!(m.ar_coeffs_y.is_empty());
    assert_eq!(&*m.ar_coeffs_cb, &[0]);
    assert_eq!(&*m.ar_coeffs_cr, &[0]);
    assert_eq!(m.cb_mult, None);
    let report = Av2Obu::inspect_slice(ACTIVE);
    assert_eq!(report.parsed.unwrap(), active);
    for absent in [
        "num_cb_points",
        "num_cr_points",
        "ar_coeffs_y",
        "cb_mult",
        "cr_offset",
        "fg_mc_identity",
    ] {
        assert!(
            !report.tree.nodes.iter().any(|n| n.name() == absent),
            "{absent}"
        );
    }
    let raw = &[5, 0x5c, 0x20, 0x40, 0, 0x20];
    let report = Av2Obu::inspect_slice(raw);
    let mono = report.parsed.unwrap();
    assert_eq!(
        mono.film_grain().unwrap().fgm_chroma_idc,
        Av2ChromaFormat::Monochrome
    );
    assert!(
        !report
            .tree
            .nodes
            .iter()
            .any(|n| n.name() == "chroma_scaling_from_luma")
    );
    partition(&report.tree, raw.len());
    for fmt in [Av2ChromaFormat::Yuv422, Av2ChromaFormat::Yuv444] {
        // These formats permit a Cr-only curve. No luma points and zero
        // lag still require the Cr coefficient width but no coefficients.
        let mut b = MsbBitWriter::new();
        b.write_bits(8, 1).unwrap();
        b.write_uvlc(fmt.as_u8().into()).unwrap();
        b.write_bits(9, 0).unwrap();
        b.write_bits(4, 1).unwrap();
        b.write_bits(5, 0).unwrap();
        b.write_bits(6, 31).unwrap();
        b.write_bits(4, 0).unwrap();
        b.write_bits(2, 2).unwrap();
        b.write_bits(4, 0).unwrap();
        b.write_bits(25, 3).unwrap();
        b.write_bits(3, 0).unwrap();
        b.write_bit(true);
        let value = Av2Obu::try_new(Av2ObuHeader::new(Kind::FilmGrain), b.into_bytes()).unwrap();
        let model = value.film_grain().unwrap().model(0).unwrap();
        assert_eq!(model.bits_per_ar_coeff_cr_minus_5, Some(2));
        assert!(model.ar_coeffs_cr.is_empty());
        assert_eq!(model.cr_offset, Some(3));
        assert_eq!(model.cb_offset, None);
        assert_eq!(model.cr_curve.as_ref().unwrap().points[0].scaling, 31);
    }
}

fn changed(start: usize, width: usize, value: u8) -> Vec<u8> {
    let mut raw = TWO.to_vec();
    for i in 0..width {
        let bit = start + i;
        let mask = 1 << (7 - bit % 8);
        raw[bit / 8] = (raw[bit / 8] & !mask)
            | if value & (1 << (width - 1 - i)) != 0 {
                mask
            } else {
                0
            };
    }
    raw
}

#[test]
fn invalid_controls_and_overflow_report_the_faulting_field_without_borrowing_a_following_obu() {
    for (raw, field, first) in [
        (changed(16, 8, 0), "fgm_update_flags", 16),
        (changed(24, 5, 5), "fgm_chroma_idc", 24),
        (changed(50, 4, 15), "num_y_points", 50),
        (changed(89, 4, 15), "num_cb_points", 89),
        (changed(116, 4, 15), "num_cr_points", 116),
        (changed(69, 3, 0), "point_y_value", 69),
        (changed(107, 4, 0), "point_cb_value", 107),
        (changed(116, 4, 0), "num_cr_points", 116),
        (changed(89, 4, 0), "num_cr_points", 93),
        (changed(290, 1, 0), "trailing_one_bit", 290),
        (changed(295, 1, 1), "trailing_zero_bit", 295),
        // Mono, two points with eight-bit increments of 255 and 1.
        (
            vec![7, 0x5c, 1, 0x45, 0xcf, 0xf0, 0, 0x80],
            "point_y_value",
            49,
        ),
    ] {
        let (report, tail) = Av2Obu::inspect_prefix(Bytes::from([&raw[..], ACTIVE].concat()));
        assert_eq!(tail.as_ref(), ACTIVE);
        let plain = Av2Obu::decode_exact(raw.as_slice()).unwrap_err();
        assert_eq!(
            plain.to_string(),
            report.parsed.unwrap_err().to_string(),
            "{field}"
        );
        let node = report
            .tree
            .nodes
            .iter()
            .find(|n| n.name() == field && n.status == NodeStatus::Invalid)
            .unwrap_or_else(|| panic!("{field}: {plain:?}"));
        assert_eq!(
            node.span.start,
            BitPos::from_total_bits(0, first),
            "{field}"
        );
        assert!(
            report
                .tree
                .diagnostics
                .iter()
                .any(|d| d.node_id == node.id && d.span == node.span)
        );
    }
    for cut in 0..TWO.len() {
        let raw = &TWO[..cut];
        let report = Av2Obu::inspect_slice(raw);
        assert_eq!(
            Av2Obu::decode_exact(raw).unwrap_err().to_string(),
            report.parsed.unwrap_err().to_string()
        );
        assert!(
            report
                .tree
                .nodes
                .iter()
                .any(|n| n.status == NodeStatus::Truncated)
        );
        if cut < 2 {
            continue;
        }
        let mut shorter = raw.to_vec();
        shorter[0] = (cut - 1) as u8;
        let (report, rest) = Av2Obu::inspect_prefix(Bytes::from([&shorter[..], ACTIVE].concat()));
        assert_eq!(rest.as_ref(), ACTIVE);
        assert_eq!(
            Av2Obu::decode_exact(shorter.as_slice())
                .unwrap_err()
                .to_string(),
            report.parsed.unwrap_err().to_string()
        );
    }
}

#[test]
fn largest_filters_and_all_slots_are_bounded_and_charged_even_when_inspection_is_clipped() {
    let mut b = MsbBitWriter::new();
    b.write_bits(8, 255).unwrap();
    b.write_uvlc(0).unwrap();
    for _ in 0..MAX_FILM_GRAIN {
        b.write_bit(false);
        for _ in 0..3 {
            b.write_bits(4, 14).unwrap();
            b.write_bits(5, 31).unwrap();
            for _ in 0..14 {
                b.write_bits(8, 1).unwrap();
                b.write_bits(8, 255).unwrap();
            }
        }
        b.write_bits(4, 15).unwrap();
        for taps in [24, 25, 25] {
            b.write_bits(2, 3).unwrap();
            for _ in 0..taps {
                b.write_bits(8, 255).unwrap();
            }
        }
        b.write_bits(4, 0).unwrap();
        b.write_bits(50, 0).unwrap();
        b.write_bits(4, 15).unwrap();
    }
    b.write_bit(true);
    let max = Av2Obu::try_new(Av2ObuHeader::new(Kind::FilmGrain), b.into_bytes()).unwrap();
    let updates = max.film_grain().unwrap();
    assert_eq!(updates.models().count(), 8);
    assert_eq!(updates.model(7).unwrap().ar_coeffs_cr.len(), 25);
    let heap_per_model = size_of::<Av2FilmGrainModel>() + 3 * 14 * 2 + 24 + 25 + 25;
    assert_eq!(
        max.retained_heap_bytes(),
        max.payload().len() + MAX_FILM_GRAIN * heap_per_model
    );
    assert!(max.encoded_len() <= Av2TemporalAssembler::MAX_PARAMETER_BYTES);
    let data = Bytes::from(max.encode_to_vec().unwrap().repeat(64));
    let plain = Av2ObuStream::decode_exact(data.clone()).unwrap();
    let traced = Av2ObuStream::inspect_bytes(data);
    assert!(traced.tree.output_budget_exhausted);
    assert_eq!(traced.parsed.unwrap(), plain);
    assert_eq!(plain.obus.len(), 64);
}

fn sequence() -> Av2Obu {
    let mut seq = IVF[46..68].to_vec();
    assert_eq!(seq[21], 0xa1);
    seq[21] = 0xa5; // film_grain_params_present
    obu(&seq)
}

fn grain_bits(b: &mut MsbBitWriter, slot: Option<u8>) {
    b.write_bit(slot.is_some());
    if let Some(id) = slot {
        b.write_bits(3, id.into()).unwrap();
        b.write_bits(16, 0x1234).unwrap();
    }
}

fn key(slot: Option<u8>) -> Av2Obu {
    let svt = obu(&IVF[68..286]);
    let mut src = MsbBitReader::new(svt.payload());
    let mut b = MsbBitWriter::new();
    for _ in 0..43 {
        b.write_bit(src.read_bit().unwrap());
    }
    grain_bits(&mut b, slot);
    b.byte_align_zero();
    let mut payload = b.into_bytes().to_vec();
    payload.extend_from_slice(&svt.payload()[6..]); // keep the actual compressed tile
    Av2Obu::try_new(svt.header(), payload.into()).unwrap()
}

#[test]
#[ignore = "requires the AVM v1.0.0 avmdec reference decoder on PATH"]
fn avm_synthesizes_both_models_and_rejects_missing_or_overlapping_slots() {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let packet = |updates: &[u8], slot: u8| {
        [
            &IVF[44..46],
            &sequence().encode_to_vec().unwrap(),
            updates,
            &key(Some(slot)).encode_to_vec().unwrap(),
        ]
        .concat()
    };
    let decode = |data: &[u8], skip: bool| {
        let mut ivf = IVF[..44].to_vec();
        ivf[24..28].copy_from_slice(&1_u32.to_le_bytes());
        ivf[32..36].copy_from_slice(&(data.len() as u32).to_le_bytes());
        ivf.extend_from_slice(data);
        let mut cmd = Command::new("avmdec");
        cmd.args([
            "--codec=av2",
            "--i420",
            "--rawvideo",
            "--threads=1",
            "--output-bit-depth=8",
        ]);
        if skip {
            cmd.arg("--skip-film-grain");
        }
        let mut child = cmd
            .args(["-o", "-", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&ivf).unwrap();
        child.wait_with_output().unwrap()
    };
    let pixels = |data: &[u8], skip: bool| {
        let out = decode(data, skip);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.stdout.len(), 128 * 96 * 3 / 2);
        out.stdout
    };
    let original = pixels(&IVF[44..286], false);
    for (updates, slot) in [(ACTIVE, 5), (TWO, 7)] {
        let data = packet(updates, slot);
        assert!(original == pixels(&data, true));
        assert!(original != pixels(&data, false));
    }
    assert!(original == pixels(&packet(TWO, 1), false));
    for missing_or_duplicate in [Vec::new(), ACTIVE.repeat(2)] {
        let out = decode(&packet(&missing_or_duplicate, 5), false);
        assert!(!out.status.success() && out.stdout.is_empty());
    }
}

// For assembly only. Intra-only, OLK or RAS with a short tile sentinel.
fn picture(kind: Kind, hint: u8, slot: Option<u8>) -> Av2Obu {
    let mut b = MsbBitWriter::new();
    b.write_bits(3, 0b111).unwrap(); // first group, no MFH, sequence 0
    match kind {
        Kind::OpenLoopKey => {
            b.write_bits(6, 0).unwrap(); // no long-term id or dependencies
            b.write_bit(true); // implicit output
            b.write_bit(false); // inherited picture size
            b.write_bits(7, hint.into()).unwrap();
            b.write_bits(3, 0).unwrap(); // refresh slot 0
        }
        Kind::LeadingTileGroup | Kind::RegularTileGroup => {
            b.write_bits(3, 0b010).unwrap(); // intra, immediate, inherited size
            b.write_bits(7, hint.into()).unwrap();
            b.write_bit(true);
            b.write_bits(3, 2).unwrap(); // refresh slot 2
        }
        Kind::RasFrame => {
            b.write_bit(true); // restricted prediction
            b.write_bits(3, 1).unwrap(); // one long-term dependency
            b.write_bits(3, 0).unwrap(); // id 0
            b.write_bit(true);
            b.write_bits(7, hint.into()).unwrap();
            b.write_bits(3, 1).unwrap();
            b.write_bits(3, 0).unwrap(); // explicitly reference slot 0
            b.write_bits(7, 127).unwrap();
            b.write_bits(7, 95).unwrap();
        }
        _ => unreachable!(),
    }
    if kind == Kind::RasFrame {
        b.write_bits(5, 0b00110).unwrap(); // quarter-pel, switchable filter
    } else {
        b.write_bits(3, 0).unwrap(); // screen content, intra BC, disable CDF
    }
    b.write_bits(8, 124).unwrap();
    b.write_bits(if kind == Kind::RasFrame { 17 } else { 15 }, 0)
        .unwrap();
    grain_bits(&mut b, slot);
    b.byte_align_zero();
    b.write_bits(8, 0xb0).unwrap();
    Av2Obu::try_new(Av2ObuHeader::new(kind), b.into_bytes()).unwrap()
}

fn layer(o: Av2Obu, t: u8, m: u8, x: u8) -> Av2Obu {
    let h = Av2ObuHeader::try_new(o.header().obu_type, t, Some((m, x))).unwrap();
    Av2Obu::try_new(h, o.payload().clone()).unwrap()
}

fn rejected<T: std::fmt::Debug>(result: Av2CodecResult<T>, at: usize, expected: Problem) {
    let error = result.unwrap_err();
    assert_eq!(error.assembly_offset(), Some(at), "{error}");
    assert!(
        matches!(error,Av2CodecError::Assembly{problem,..} if problem==expected),
        "{error}"
    );
}

#[test]
fn real_key_selects_prior_models_and_updates_do_not_change_the_decoder_configuration() {
    let mut a = Av2TemporalAssembler::default();
    let first = a
        .assemble_external_unit(44, vec![sequence(), obu(TWO), obu(ACTIVE), key(Some(5))])
        .unwrap();
    assert!(first.is_closed_random_access());
    let f = &first.frames()[0];
    assert_eq!(f.info().fgm_id, Some(5));
    assert_eq!(f.info().grain_seed, Some(0x1234));
    assert_eq!(f.film_grain(), obu(ACTIVE).film_grain().unwrap().model(5));
    assert_eq!(f.film_grain_offset(), Some(first.obus()[2].offset));
    assert_eq!(f.film_grain_obu(), Some(&obu(ACTIVE)));
    assert!(!f.film_grain_is_external());
    let next = a
        .assemble_external_unit(400, vec![picture(Kind::RegularTileGroup, 1, Some(7))])
        .unwrap();
    assert_eq!(next.random_access(), Av2RandomAccess::NotSignalled);
    assert_eq!(next.frames()[0].film_grain_offset(), Some(66));
    assert_eq!(next.frames()[0].film_grain_obu(), Some(&obu(TWO)));
    assert!(next.frames()[0].film_grain().unwrap().fg_mc_identity);
    let replacement = a
        .assemble_external_unit(
            500,
            vec![empty(7), picture(Kind::RegularTileGroup, 2, Some(7))],
        )
        .unwrap();
    let new = &replacement.frames()[0];
    assert_eq!(new.film_grain_offset(), Some(500));
    assert!(!new.film_grain().unwrap().fg_mc_identity);
    assert!(next.frames()[0].film_grain().unwrap().fg_mc_identity);
    assert!(f.config().same_decoder_config(new.config()));
    assert!(a.parameter_offsets().any(|n| n == 66)); // slot 1 still uses TWO
    let untouched = a
        .assemble_external_unit(600, vec![picture(Kind::RegularTileGroup, 3, Some(1))])
        .unwrap();
    assert_eq!(untouched.frames()[0].film_grain_offset(), Some(66));
    let unused = a
        .assemble_external_unit(700, vec![picture(Kind::RegularTileGroup, 4, None)])
        .unwrap();
    let no_model = &unused.frames()[0];
    assert!(no_model.film_grain().is_none() && no_model.film_grain_obu().is_none());
    assert_eq!(no_model.film_grain_offset(), None);
    assert!(
        next.retained_heap_bytes() >= unused.retained_heap_bytes() + obu(TWO).retained_heap_bytes()
    );
    let closed = a
        .assemble_external_unit(800, vec![sequence(), obu(ACTIVE), key(None)])
        .unwrap();
    assert!(closed.is_closed_random_access());
    assert!(!a.parameter_offsets().any(|n| n == 66));
}

#[test]
fn duplicate_slots_are_checked_per_coded_frame_and_a_show_instruction_can_redefine_one() {
    let mut a = Av2TemporalAssembler::default();
    rejected(
        a.assemble_external_unit(10, vec![sequence(), obu(TWO), empty(7), key(None)]),
        10 + sequence().encoded_len() + TWO.len(),
        Problem::DuplicateFilmGrain(7),
    );
    assert_eq!(a.parameter_offsets().count(), 0);
    // A hidden CLK does not code apply_grain. A following SEF has its own
    // prefix, selected model and seed in the same temporal unit.
    let hidden = obu(&[8, 0x10, 0xe4, 4, 0x0f, 0x80, 0, 0, 0xb0]);
    let mut b = MsbBitWriter::new();
    b.write_bits(6, 0b110001).unwrap(); // slot 0, derive its order hint
    grain_bits(&mut b, Some(5));
    b.write_bit(true); // trailing_one_bit
    let show = Av2Obu::try_new(Av2ObuHeader::new(Kind::RegularSef), b.into_bytes()).unwrap();
    a.install_external_parameters(200, &[sequence(), obu(ACTIVE)])
        .unwrap();
    let unit = a
        .assemble_external_unit(300, vec![sequence(), empty(5), hidden, obu(ACTIVE), show])
        .unwrap();
    assert!(unit.is_closed_random_access());
    assert_eq!(unit.frames().len(), 2);
    assert!(unit.frames()[0].film_grain().is_none());
    assert_eq!(
        unit.frames()[1].film_grain_offset(),
        Some(unit.obus()[3].offset)
    );
    assert_eq!(unit.frames()[1].film_grain_obu(), Some(&obu(ACTIVE)));
    assert!(unit.config().is_some());
    // Rewriting the original value for the SEF does not restore the
    // external definition superseded by the preceding hidden picture.
    rejected(
        a.assemble_external_unit(600, vec![key(Some(5))]),
        600,
        Problem::MissingFilmGrain(5),
    );
}

#[test]
fn random_access_requires_selected_models_to_be_independently_available() {
    for kind in [Kind::ClosedLoopKey, Kind::OpenLoopKey, Kind::RasFrame] {
        let access = || {
            if kind == Kind::ClosedLoopKey {
                key(Some(5))
            } else {
                picture(kind, 1, Some(5))
            }
        };
        let mut a = Av2TemporalAssembler::default();
        let setup = || vec![sequence(), obu(ACTIVE), key(None)];
        a.assemble_external_unit(0, setup()).unwrap();
        rejected(
            a.assemble_external_unit(300, vec![sequence(), access()]),
            322,
            Problem::MissingFilmGrain(5),
        );
        a.assemble_external_unit(600, setup()).unwrap();
        let local = a
            .assemble_external_unit(900, vec![sequence(), obu(ACTIVE), access()])
            .unwrap();
        assert_eq!(
            local.random_access(),
            if kind == Kind::ClosedLoopKey {
                Av2RandomAccess::Closed
            } else {
                Av2RandomAccess::OpenOrSwitch
            }
        );
        assert_eq!(local.frames()[0].film_grain_offset(), Some(922));
        assert_eq!(local.frames()[0].info().fgm_id, Some(5));
    }
}

#[test]
fn only_an_applied_model_checks_chroma_and_direct_temporal_and_embedded_dependencies() {
    let mut a = Av2TemporalAssembler::default();
    let mono = obu(&[5, 0x5c, 0x20, 0x40, 0, 0x20]);
    let unused = a
        .assemble_external_unit(0, vec![sequence(), mono.clone(), key(None)])
        .unwrap();
    assert!(unused.is_closed_random_access());
    rejected(
        a.assemble_external_unit(400, vec![picture(Kind::RegularTileGroup, 1, Some(5))]),
        400,
        Problem::FilmGrainChroma(5),
    );
    a.install_external_parameters(10, &[sequence(), layer(obu(ACTIVE), 1, 0, 0)])
        .unwrap();
    rejected(
        a.assemble_external_unit(500, vec![key(Some(5))]),
        500,
        Problem::FilmGrainLayer(5),
    );
    rejected(
        a.assemble_external_unit(600, vec![layer(empty(5), 1, 0, 0), key(Some(5))]),
        608,
        Problem::ObuOrder,
    );

    // M2 depends directly on M1, indirectly on M0. Section 6.17.10.1
    // uses the dependency map itself, not the transitive presence map.
    let multi = obu(&[
        0x16, 4, 0x88, 0x0a, 1, 0x46, 0x6f, 0xf7, 0xd5, 0x7c, 0x41, 0xe2, 0xee, 0x69, 0x31, 0x8b,
        0x2b, 0x17, 0xef, 0x4d, 0xcd, 0x15, 0xa5,
    ]);
    let mut b = MsbBitWriter::new();
    b.write_bits(3, 7).unwrap(); // first tile group, no MFH, sequence 0
    b.write_bits(3, 1).unwrap(); // long-term id plus one
    b.write_bits(2, 2).unwrap(); // immediate output, inherited size
    b.write_bits(7, 4).unwrap();
    b.write_bits(3, 2).unwrap(); // explicit refresh slot for a multi-layer CLK
    b.write_bits(3, 0).unwrap();
    b.write_bits(8, 124).unwrap();
    b.write_bits(15, 0).unwrap();
    grain_bits(&mut b, Some(5));
    b.byte_align_zero();
    b.write_bits(8, 0xb0).unwrap();
    let m2 = layer(
        Av2Obu::try_new(Av2ObuHeader::new(Kind::ClosedLoopKey), b.into_bytes()).unwrap(),
        0,
        2,
        0,
    );
    a.install_external_parameters(10, &[multi.clone(), obu(ACTIVE)])
        .unwrap();
    rejected(
        a.assemble_external_unit(700, vec![m2.clone()]),
        700,
        Problem::FilmGrainLayer(5),
    );
    a.install_external_parameters(10, &[multi, layer(obu(ACTIVE), 0, 1, 0)])
        .unwrap();
    let selected = a.assemble_external_unit(800, vec![m2]).unwrap();
    assert!(selected.frames()[0].film_grain_is_external());
    assert_eq!(selected.frames()[0].film_grain_offset(), Some(33));
}

#[test]
fn extended_layers_never_share_slots_and_parameter_bytes_are_bounded() {
    let mut a = Av2TemporalAssembler::default();
    let other = || layer(key(Some(5)), 0, 0, 1);
    a.install_external_parameters(40, &[sequence(), obu(ACTIVE), layer(sequence(), 0, 0, 1)])
        .unwrap();
    rejected(
        a.assemble_external_unit(300, vec![other()]),
        300,
        Problem::MissingFilmGrain(5),
    );
    let unit = a
        .assemble_external_unit(400, vec![key(Some(5)), layer(empty(5), 0, 0, 1), other()])
        .unwrap();
    assert_eq!(unit.frames()[0].film_grain_offset(), Some(62));
    assert!(unit.frames()[0].film_grain_is_external());
    assert_eq!(
        unit.frames()[1].film_grain_offset(),
        Some(unit.obus()[1].offset)
    );
    assert!(!unit.frames()[1].film_grain_is_external());
    assert_ne!(unit.frames()[0].film_grain(), unit.frames()[1].film_grain());
    let mut payload = obu(ACTIVE).payload().to_vec();
    payload.resize(Av2TemporalAssembler::MAX_PARAMETER_BYTES, 0);
    let oversized = Av2Obu::try_new(Av2ObuHeader::new(Kind::FilmGrain), payload.into()).unwrap();
    rejected(
        a.assemble_external_unit(800, vec![oversized.clone(), key(None)]),
        800,
        Problem::ParameterLimit,
    );
    rejected(
        a.install_external_parameters(1000, &[oversized]),
        1000,
        Problem::ParameterLimit,
    );
    assert_eq!(a.parameter_offsets().count(), 0);
}

#[test]
fn supersession_is_per_slot_and_commits_only_for_complete_units() {
    let mut a = Av2TemporalAssembler::default();
    a.install_external_parameters(70, &[sequence(), obu(TWO)])
        .unwrap();
    let start = a.assemble_external_unit(200, vec![key(Some(7))]).unwrap();
    assert!(start.is_closed_random_access());
    assert!(start.frames()[0].film_grain_is_external());
    assert_eq!(start.frames()[0].film_grain_offset(), Some(92));
    rejected(
        a.assemble_external_unit(500, vec![empty(7), empty(7), key(None)]),
        507,
        Problem::DuplicateFilmGrain(7),
    );
    let restored = a.assemble_external_unit(600, vec![key(Some(7))]).unwrap();
    assert_eq!(
        restored.frames()[0].film_grain(),
        start.frames()[0].film_grain()
    );
    // Slot 1 is repeated with a different update mask. Slot 7 changes.
    a.assemble_external_unit(
        900,
        vec![
            empty(1),
            empty(7),
            picture(Kind::RegularTileGroup, 1, Some(7)),
        ],
    )
    .unwrap();
    let same = a.assemble_external_unit(1000, vec![key(Some(1))]).unwrap();
    assert!(same.frames()[0].film_grain_is_external());
    assert_eq!(same.frames()[0].film_grain_offset(), Some(92));
    for at in [1300, 1600] {
        rejected(
            a.assemble_external_unit(at, vec![key(Some(7))]),
            at,
            Problem::MissingFilmGrain(7),
        );
    }
    assert!(start.frames()[0].film_grain().unwrap().fg_mc_identity);
    a.reset();
    assert_eq!(a.parameter_offsets().count(), 0);
}

#[test]
fn a_pre_open_model_is_available_only_while_decoding_leading_units() {
    let mut a = Av2TemporalAssembler::default();
    let start = || vec![sequence(), obu(ACTIVE), key(None)];
    let open = || vec![sequence(), picture(Kind::OpenLoopKey, 4, None)];
    a.assemble_external_unit(0, start()).unwrap();
    a.assemble_external_unit(300, open()).unwrap();
    // A cold start at this OLK drops these TUs (§§7.3.8.1, 7.4.4).
    // Sequential decoding still binds the original physical declaration.
    for hint in [1, 2] {
        let unit = a
            .assemble_external_unit(
                400 + usize::from(hint) * 100,
                vec![picture(Kind::LeadingTileGroup, hint, Some(5))],
            )
            .unwrap();
        assert_eq!(unit.frames()[0].film_grain_offset(), Some(22));
        assert!(!unit.frames()[0].film_grain_is_external());
    }
    a.assemble_external_unit(700, vec![picture(Kind::RegularTileGroup, 5, None)])
        .unwrap();
    assert!(!a.parameter_offsets().any(|at| at == 22));
    rejected(
        a.assemble_external_unit(800, vec![picture(Kind::RegularTileGroup, 6, Some(5))]),
        800,
        Problem::MissingFilmGrain(5),
    );

    // A regular update at the OLK supersedes the old binding immediately.
    a.assemble_external_unit(1000, start()).unwrap();
    let mut local = open();
    local.insert(1, empty(5));
    a.assemble_external_unit(1300, local).unwrap();
    for (at, kind, hint) in [
        (1400, Kind::LeadingTileGroup, 1),
        (1500, Kind::RegularTileGroup, 5),
    ] {
        let unit = a
            .assemble_external_unit(at, vec![picture(kind, hint, Some(5))])
            .unwrap();
        assert_eq!(unit.frames()[0].film_grain_offset(), Some(1322));
    }

    // A persistent external SH and model also work without an in-band repetition.
    a.install_external_parameters(2000, &[sequence(), obu(ACTIVE)])
        .unwrap();
    a.assemble_external_unit(2200, vec![key(None)]).unwrap();
    let external = a
        .assemble_external_unit(2500, vec![picture(Kind::OpenLoopKey, 4, Some(5))])
        .unwrap();
    let leading = a
        .assemble_external_unit(2600, vec![picture(Kind::LeadingTileGroup, 1, Some(5))])
        .unwrap();
    let same = a
        .assemble_external_unit(
            2700,
            vec![obu(ACTIVE), picture(Kind::LeadingTileGroup, 2, Some(5))],
        )
        .unwrap();
    assert_eq!(same.frames()[0].film_grain_offset(), Some(2700));
    let regular = a
        .assemble_external_unit(2800, vec![picture(Kind::RegularTileGroup, 5, Some(5))])
        .unwrap();
    for unit in [external, leading, regular] {
        assert!(unit.frames()[0].film_grain_is_external());
        assert_eq!(unit.frames()[0].film_grain_offset(), Some(2022));
    }
    assert!(!a.parameter_offsets().any(|at| at == 2700));
}

#[test]
fn an_identical_leading_fgm_cannot_supply_the_next_regular_picture() {
    for external in [false, true] {
        let mut a = Av2TemporalAssembler::default();
        if external {
            a.install_external_parameters(1000, &[sequence(), obu(ACTIVE)])
                .unwrap();
        }
        a.assemble_external_unit(20, vec![sequence(), key(None)])
            .unwrap();
        let open = picture(Kind::OpenLoopKey, 4, None);
        a.assemble_external_unit(300, vec![sequence(), obu(ACTIVE), open])
            .unwrap();
        let leading = picture(Kind::LeadingTileGroup, 2, Some(5));
        let unit = a
            .assemble_external_unit(400, vec![obu(ACTIVE), leading])
            .unwrap();
        assert_eq!(unit.frames()[0].film_grain_offset(), Some(400));
        let regular = picture(Kind::RegularTileGroup, 5, Some(5));
        let result = a.clone().assemble_external_unit(500, vec![regular.clone()]);
        if external {
            let unit = result.unwrap();
            assert!(unit.frames()[0].film_grain_is_external());
            assert_eq!(unit.frames()[0].film_grain_offset(), Some(1022));
        } else {
            rejected(result, 500, Problem::MissingFilmGrain(5));
        }
        let refreshed = a
            .assemble_external_unit(500, vec![obu(ACTIVE), regular])
            .unwrap();
        assert_eq!(refreshed.frames()[0].film_grain_offset(), Some(500));
        assert!(!a.parameter_offsets().any(|v| v == 322 || v == 400));
    }
}

#[test]
fn leading_updates_are_available_to_leading_frames_only() {
    let mut a = Av2TemporalAssembler::default();
    let access = || {
        vec![
            sequence(),
            obu(CI),
            empty(7),
            picture(Kind::OpenLoopKey, 4, None),
        ]
    };
    a.assemble_external_unit(0, access()).unwrap();
    let prefix = || {
        vec![
            obu(CI),
            obu(ACTIVE),
            picture(Kind::LeadingTileGroup, 1, Some(5)),
        ]
    };
    let leading = a.assemble_external_unit(100, prefix()).unwrap();
    assert_eq!(leading.frames()[0].film_grain_offset(), Some(104));
    assert_eq!(leading.config().unwrap().content_offset(), Some(100));
    let again = a
        .assemble_external_unit(200, vec![picture(Kind::LeadingTileGroup, 2, Some(5))])
        .unwrap();
    assert_eq!(again.frames()[0].film_grain_offset(), Some(104));
    assert_eq!(again.config().unwrap().content_offset(), Some(100));
    let regular = a
        .assemble_external_unit(300, vec![picture(Kind::RegularTileGroup, 5, Some(7))])
        .unwrap();
    assert_eq!(regular.frames()[0].film_grain_offset(), Some(26));
    assert_eq!(regular.config().unwrap().content_offset(), Some(22));
    assert!(
        !a.parameter_offsets()
            .any(|offset| matches!(offset, 100 | 104))
    );
    rejected(
        a.assemble_external_unit(400, vec![picture(Kind::RegularTileGroup, 6, Some(5))]),
        400,
        Problem::MissingFilmGrain(5),
    );
    a.assemble_external_unit(500, access()).unwrap();
    a.assemble_external_unit(600, prefix()).unwrap();
    let repeated = a
        .assemble_external_unit(
            700,
            vec![empty(5), picture(Kind::RegularTileGroup, 5, Some(5))],
        )
        .unwrap();
    assert_eq!(repeated.frames()[0].film_grain_offset(), Some(700));
    assert_eq!(repeated.config().unwrap().content_offset(), Some(522));
}
