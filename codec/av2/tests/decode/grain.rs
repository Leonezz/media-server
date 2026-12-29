use super::*;
use wire_codec::{BitRead, BitWrite, MsbBitReader, MsbBitWriter, WireEncode};

// The independent vectors in film_grain.rs. Slot 5 shares the luma
// curve, 1 is empty, 7 has three curves and nonzero AR coefficients.
const SHARED: &[u8] = &[
    0x0b, 0x5c, 0x20, 0xcb, 0xa0, 0x14, 0x7f, 0xd0, 1, 2, 1, 0x60,
];
const TWO: &[u8] = &[
    0x24, 0x5c, 0x82, 0x80, 0, 0, 0x0d, 0x56, 0x1a, 0x82, 0x7f, 0x93, 0x01, 0x2e, 0xa1, 0x0d, 0xcd,
    0x01, 0xf8, 0x39, 0x03, 0xf8, 0x01, 0x7b, 0, 0xff, 0x80, 0x02, 0x7f, 0xec, 0x6b, 0xbf, 0xf8,
    0x48, 0x54, 0x07, 0xe0,
];
const ORIGINAL_KEY: &str = "ef802620d335dc8c6489702ca64d08c7b3b95821a0633a36806ed0b59c30e835";
const GRAIN_KEY: &str = "bcd9b0c2058f5956ed4e413cc6b83694bff7c03fc08bb16e41e5665fc46f5805";

fn obu(raw: &[u8]) -> Av2Obu {
    Av2Obu::decode_exact(raw).unwrap()
}

fn sequence(ivf: &[u8], bit: usize) -> Av2Obu {
    let mut seq = ivf[46..68].to_vec();
    seq[bit / 8] |= 0x80 >> (bit % 8);
    let seq = obu(&seq);
    assert!(seq.sequence_syntax().unwrap().film_grain_params_present);
    seq
}

// Insert the grain selection after the original frame header (§5.18.10).
// Preserve is_first_tile_group and every byte of the actual coded tile.
fn producer(raw: &[u8], header_bits: usize, grain: Option<(u8, u16)>) -> Av2Obu {
    let original = obu(raw);
    let mut src = MsbBitReader::new(original.payload());
    let mut bits = MsbBitWriter::new();
    for _ in 0..=header_bits {
        bits.write_bit(src.read_bit().unwrap());
    }
    bits.write_bit(grain.is_some());
    if let Some((id, seed)) = grain {
        bits.write_bits(3, id.into()).unwrap();
        bits.write_bits(16, seed.into()).unwrap();
    }
    bits.byte_align_zero();
    bits.write_bytes(&original.payload()[(header_bits + 1).div_ceil(8)..])
        .unwrap();
    Av2Obu::try_new(original.header(), bits.into_bytes()).unwrap()
}

const TEN: &[u8] = include_bytes!("../data/reordered-ten-bit.ivf");

fn reordered(depth: u8, external: bool) -> Vec<Av2TemporalUnit> {
    // Byte ranges exclude the IVF record headers and temporal delimiters.
    // Each tuple ends with the fixture's original frame_header bit length.
    let (ivf, flag, layout) = match depth {
        8 => (
            IVF,
            173,
            &[(68, 286, 42), (300, 530, 68), (532, 551, 75)][..],
        ),
        10 => (
            TEN,
            170,
            &[
                (68, 969, 58),
                (983, 2163, 69),
                (2165, 3433, 83),
                (3435, 4780, 86),
                (4794, 6118, 86),
            ][..],
        ),
        _ => unreachable!(),
    };
    let mut parser = Av2TemporalAssembler::default();
    let mut prefix = vec![sequence(ivf, flag), obu(SHARED), obu(TWO)];
    if external {
        parser.install_external_parameters(8192, &prefix).unwrap();
        prefix.clear();
    }
    let mut units = Vec::new();
    for (i, &(start, end, bits)) in layout.iter().enumerate() {
        let selection = match i {
            0 => Some((5, 0x1234)),
            1 => Some((7, 0x5678)), // first use of the early definition
            _ if i + 1 == layout.len() => {
                let mut small = SHARED.to_vec();
                *small.last_mut().unwrap() = 0x20; // switch slot 5 to 16x16 blocks
                prefix.push(obu(&small));
                Some((5, 0x98ab))
            }
            2 => None,
            3 => Some((1, 0x4567)), // selected model has no scaling points
            _ => unreachable!(),
        };
        prefix.push(producer(&ivf[start..end], bits, selection));
        let unit = parser
            .assemble_external_unit(start, std::mem::take(&mut prefix))
            .unwrap();
        let frame = &unit.frames()[0];
        assert_eq!(frame.info().fgm_id.zip(frame.info().grain_seed), selection);
        assert_eq!(
            frame.film_grain_is_external(),
            external && selection.is_some() && i + 1 < layout.len()
        );
        units.push(unit);
    }
    units
}

pub(super) fn ordered(units: &[Av2TemporalUnit], mode: OutputMode) -> Vec<Picture> {
    let mut pictures = decode_mode(units, mode);
    assert_eq!(pictures.len(), units.len());
    assert!(pictures.iter().all(|pic| pic.output_mode() == mode));
    pictures.sort_by_key(Picture::order_hint);
    pictures
}

#[test]
fn both_modes_match_avm_across_early_external_and_replaced_models() {
    // AVM v1.0.0 rawvideo, without and with grain synthesis respectively.
    for (depth, base, display) in [
        (
            8,
            "690eb0e77a4fa7811711cec21bac9980a44bec70eb4724a131598876d8055ba0",
            "0b7294eec12fe9d2939a972dc1daae75ed557719ea16277a86808acc74b96a14",
        ),
        (
            10,
            "9c6122fbd3d37d26205bee648136b9601e0e1a87122da54d98f1b1daf9216457",
            "47a26588f703c74919fa8a21b9a45a8f92e0e4593485dc7c6bad1fa38d7f2ed2",
        ),
    ] {
        for external in [false, true] {
            let units = reordered(depth, external);
            let plain = ordered(&units, OutputMode::Reconstruction);
            let grained = ordered(&units, OutputMode::Display);
            assert_eq!(pixel_hash(&plain), base);
            assert_eq!(pixel_hash(&grained), display);
            for (original, rendered) in plain.iter().zip(&grained) {
                let same = depth == 10 && matches!(original.order_hint(), Some(1 | 2));
                assert_eq!(
                    pixel_hash(std::slice::from_ref(original))
                        == pixel_hash(std::slice::from_ref(rendered)),
                    same
                );
            }
        }
    }
}

#[test]
fn unused_monochrome_model_does_not_reach_the_420_pixel_decoder() {
    for seq in [obu(&IVF[46..68]), sequence(IVF, 173)] {
        // AVM accepts this unselected monochrome slot 5 in both cases.
        // With film_grain_params_present set, the first original alignment
        // zero is now apply_grain = 0.
        let bytes = [
            &IVF[44..46],
            &seq.encode_to_vec().unwrap(),
            &[5, 0x5c, 0x20, 0x40, 0, 0x20],
            &IVF[68..286],
        ]
        .concat();
        let units = assemble(&bytes, &[(0, bytes.len())]);
        assert!(units[0].is_closed_random_access());
        assert!(units[0].frames()[0].film_grain_obu().is_none());
        for mode in [OutputMode::Reconstruction, OutputMode::Display] {
            let pictures = decode_mode(&units, mode);
            assert_eq!(pictures[0].output_mode(), mode);
            assert_eq!(pixel_hash(&pictures), ORIGINAL_KEY);
        }
    }
}

// AVM v1.0.0, 64x64 monochrome checkerboards (--film-grain-test=1,
// --qp=120 --cpu-used=9 --full-still-picture-hdr). Both encodes use the
// same FGM. The 10-bit source also has a 0..3 ramp within each square.
const MONO_8_SEQ: &[u8] = &[
    0x13, 0x04, 0x80, 0x04, 0x84, 0x15, 0x5f, 0xff, 0x06, 0x1f, 0x77, 0x35, 0x04, 0xd5, 0xf8, 0xdd,
    0xfc, 0x56, 0x55, 0x40,
];
const MONO_GRAIN: &[u8] = &[
    0x2e, 0x5c, 0x01, 0x5d, 0xf1, 0x00, 0x00, 0x98, 0x80, 0x89, 0x00, 0x8a, 0x00, 0x7a, 0x80, 0x88,
    0x80, 0xb8, 0x00, 0xf9, 0x00, 0xf9, 0x81, 0x09, 0x00, 0xfb, 0x00, 0xfa, 0x80, 0xfb, 0x01, 0x4b,
    0x8e, 0xe0, 0x20, 0x11, 0xa0, 0x20, 0x20, 0x0d, 0x39, 0x15, 0x60, 0x13, 0x74, 0xa1, 0xa0,
];
const MONO_8_KEY: &[u8] = &[
    0x23, 0x10, 0xf0, 0x07, 0x5e, 0x00, 0x04, 0x00, 0x2b, 0x80, 0xc7, 0x90, 0x69, 0x94, 0x08, 0x76,
    0xe7, 0x01, 0xd6, 0xd1, 0xc1, 0xe0, 0x96, 0xc6, 0xee, 0x4a, 0xae, 0xbb, 0x49, 0x9f, 0x86, 0x84,
    0x23, 0x1d, 0x5c, 0x40,
];
const MONO_10_SEQ: &[u8] = &[
    0x12, 0x04, 0x80, 0x05, 0x10, 0x55, 0x7f, 0xfc, 0x18, 0x7d, 0xdc, 0xd4, 0x13, 0x57, 0xe3, 0x77,
    0xf1, 0x59, 0x55,
];
const MONO_10_KEY: &[u8] = &[
    0x22, 0x10, 0xf0, 0x07, 0x55, 0x00, 0x02, 0x00, 0x15, 0xc0, 0xc7, 0x4c, 0xa1, 0xcd, 0x9a, 0x97,
    0x30, 0x66, 0xc6, 0x1f, 0x5c, 0xbd, 0xac, 0x80, 0x3b, 0x9f, 0xce, 0x69, 0x6b, 0xf4, 0xfc, 0xa6,
    0xde, 0xa0, 0x52,
];

// SVT sequence headers with film_grain_params_present set. Crop two pixels
// on the left and top, and for the odd cases one on the right and bottom.
const CROP_SEQ: &[u8] = &[
    0x16, 0x04, 0x80, 0x0a, 0x00, 0x19, 0xbf, 0xdf, 0xbb, 0xd4, 0x41, 0xe2, 0xee, 0x69, 0x31, 0x8b,
    0x2b, 0x17, 0xef, 0x4d, 0xcd, 0x15, 0xa5,
];
const ODD_8_SEQ: &[u8] = &[
    0x17, 0x04, 0x80, 0x0a, 0x00, 0x19, 0xbf, 0xdf, 0xb4, 0xd5, 0x44, 0x1e, 0x2e, 0xe6, 0x93, 0x18,
    0xb2, 0xb1, 0x7e, 0xf4, 0xdc, 0xd1, 0x5a, 0x50,
];
const ODD_10_SEQ: &[u8] = &[
    0x17, 0x04, 0x80, 0x0c, 0x00, 0x76, 0xff, 0xff, 0x69, 0xaa, 0x98, 0x3e, 0x5d, 0xcd, 0x26, 0x31,
    0x65, 0x62, 0xfd, 0xe9, 0xb9, 0xc5, 0x6a, 0x80,
];

// §5.18.10.2 field vectors for odd crops. Both use overlapping 16x16
// blocks and a non-constant curve (0,9), (75,251), (181,1), (255,221).
// The first omits Y entirely and mixes Y and chroma for the scaling index.
// The second uses the maximum AR lag of three with luma-derived chroma.
const CHROMA_ONLY: &[u8] = &[
    0x21, 0x5c, 0x20, 0x81, 0x3e, 0x00, 0x12, 0x97, 0xf6, 0xd4, 0x02, 0x95, 0xba, 0x7f, 0x00, 0xbc,
    0xc9, 0x05, 0x36, 0xcf, 0x11, 0x13, 0xf2, 0x47, 0xe8, 0xb0, 0x46, 0x7b, 0x98, 0x9d, 0x8b, 0x8c,
    0x82, 0x40,
];
const MAX_LAG: &[u8] = &[
    0x3c, 0x5c, 0x20, 0xd3, 0xe0, 0x01, 0x29, 0x7f, 0x6d, 0x40, 0x29, 0x5b, 0xa6, 0x05, 0x97, 0x13,
    0x70, 0x37, 0x64, 0x8f, 0xd1, 0x61, 0xb3, 0x47, 0x87, 0x97, 0x51, 0x3f, 0x08, 0x9f, 0x93, 0x4f,
    0xaa, 0xa0, 0x5d, 0x82, 0xcb, 0x89, 0xb8, 0x1b, 0xb2, 0x47, 0xe8, 0xb0, 0x1f, 0xa2, 0xc3, 0x66,
    0x8f, 0x0f, 0x2e, 0xa2, 0x7e, 0x4d, 0x3e, 0xaa, 0x81, 0x76, 0x0b, 0x2e, 0x92,
];

fn single(seq: &[u8], grain: &[u8], key: Av2Obu) -> Vec<Av2TemporalUnit> {
    let data = [&IVF[44..46], seq, grain, &key.encode_to_vec().unwrap()].concat();
    assemble(&data, &[(0, data.len())])
}

fn cropped(seq: &[u8], grain: &[u8], depth: u8) -> Vec<Av2TemporalUnit> {
    let (key, bits) = if depth == 8 {
        (&IVF[68..286], 42)
    } else {
        (&TEN[68..969], 58)
    };
    single(seq, grain, producer(key, bits, Some((5, 0x1234))))
}

pub(super) fn visible_bytes(pic: &Picture) -> Vec<u8> {
    let (width, height) = pic.size();
    let mut bytes = Vec::new();
    for c in 0..=3 {
        let (w, h) = match (c, pic.chroma_format()) {
            (0, _) => (width, height),
            (3, _) | (_, Av2ChromaFormat::Monochrome) => (0, 0),
            (_, Av2ChromaFormat::Yuv420) => (width.div_ceil(2), height.div_ceil(2)),
            (_, Av2ChromaFormat::Yuv422) => (width.div_ceil(2), height),
            (_, Av2ChromaFormat::Yuv444) => (width, height),
        };
        let (w, h) = (w as usize, h as usize);
        let mut rows = 0;
        if pic.bit_depth() == 8 {
            assert_eq!(pic.rows_u16(c).count(), 0);
            for row in pic.rows_u8(c) {
                assert_eq!(row.len(), w);
                bytes.extend_from_slice(row);
                rows += 1;
            }
        } else {
            assert_eq!(pic.rows_u8(c).count(), 0);
            for row in pic.rows_u16(c) {
                assert_eq!(row.len(), w);
                bytes.extend(row.iter().flat_map(|v| v.to_le_bytes()));
                rows += 1;
            }
        }
        assert_eq!(rows, h, "component {c}");
    }
    bytes
}

// Raw visible Y, Cb, Cr in display order, 10-bit samples in little-endian
// words. The independent digests are from avmdec 1.0.0 with and without
// --skip-film-grain. The optional reference test below compares every byte.
fn verify_key(
    units: &[Av2TemporalUnit],
    depth: u8,
    size: (u32, u32),
    format: Av2ChromaFormat,
    base: &str,
    display: &str,
) {
    for (mode, expected) in [
        (OutputMode::Reconstruction, base),
        (OutputMode::Display, display),
    ] {
        let pics = decode_mode(units, mode);
        assert_eq!(pics.len(), 1);
        let pic = &pics[0];
        assert_eq!(pic.output_mode(), mode);
        assert_eq!(pic.size(), size);
        assert_eq!(pic.bit_depth(), depth);
        assert_eq!(pic.chroma_format(), format);
        assert_eq!(
            format!("{:x}", Sha256::digest(visible_bytes(pic))),
            expected,
            "{depth} bit {mode:?}"
        );
    }
}

#[test]
fn crop_precedes_grain_synthesis() {
    verify_key(
        &cropped(CROP_SEQ, SHARED, 8),
        8,
        (126, 94),
        Av2ChromaFormat::Yuv420,
        "637659336561024272cfcd4f4c33f9bc03d63b388439582819eb29a92cf0d8b0",
        "cf313660388cdf3993deb5824260b5cc588e2a2fb13c2cf12885252e775f7e17",
    );
}

#[test]
fn odd_visible_crops_keep_the_final_chroma_column_and_row() {
    verify_key(
        &cropped(ODD_8_SEQ, CHROMA_ONLY, 8),
        8,
        (125, 93),
        Av2ChromaFormat::Yuv420,
        "aeb160584d79a3b450eb2c2acf030856c736737b45c94c280cdfa0744df80f9f",
        "55531f8e45ab857fb50432b50ae6177a9fa65b456cf89a6bcdddd0a1653b647e",
    );
    verify_key(
        &cropped(ODD_10_SEQ, MAX_LAG, 10),
        10,
        (253, 125),
        Av2ChromaFormat::Yuv420,
        "8cd0231c9d2a6b0ee6b575912b128209e930d9e554b37348470613c70cfbc9e8",
        "ac16bc56351683e8ba3478e7779583185bf9460f11ef0bcfb02e769e84cdf70a",
    );
}

// AVM 1.0.0 --num-streams=2 --rawvideo. After the MSDO permutation,
// two P pictures share one TU. Only one logical stream uses grain.
#[test]
fn a_grain_model_follows_its_stream_across_an_msdo_swap() {
    use codec_av2::{assembly::Av2AssemblyError, errors::Av2CodecError, obu::Av2ObuHeader};
    let mut data = *include_bytes!("../data/avm-x-swap.obu");
    for pos in [33, 75, 153] {
        data[pos] |= 0x20; // film_grain_params_present in each SH
    }
    let reheader = |source: &[u8], x: u8| {
        let o = obu(source);
        let h = Av2ObuHeader::try_new(o.header().obu_type, 0, (x != 0).then_some((0, x))).unwrap();
        Av2Obu::try_new(h, o.payload().clone())
            .unwrap()
            .encode_to_vec()
            .unwrap()
    };
    let model = reheader(MONO_GRAIN, 1);
    let key = reheader(&data[81..96], 0);
    let grained = |source: &[u8]| {
        producer(source, 43, Some((0, 0x1234)))
            .encode_to_vec()
            .unwrap()
    };
    let x0 = grained(&data[98..108]);
    let x1 = grained(&data[108..119]);
    let forward = [&data[..81], &model, &data[81..96], &data[119..176]].concat();
    let reverse = [
        &data[..38],
        MONO_GRAIN,
        &key,
        &data[52..96],
        &data[119..130],
        &data[11..52],
        &data[174..176],
        &data[98..108],
    ]
    .concat();
    let empty = [5, 0x5c, 1, 0x40, 0, 0x20];
    let display = "120ee5698d176730ac88f00258c200b68970eac6b5496731735b31a9009c5fbc";
    let raw = "ea444da760b97200de03e444647d101bde3ca2d8e535798725bedb61d2a95c74";
    for (stream, index, offset, original, expected) in [
        (
            [&forward[..], &x0, &data[188..]].concat(),
            0,
            81,
            &model[..],
            display,
        ),
        ([&reverse[..], &x1].concat(), 1, 38, MONO_GRAIN, display),
        // A local update in the consuming TU supersedes the old slot.
        (
            [&forward[..], &empty, &x0, &data[188..]].concat(),
            0,
            forward.len(),
            &empty[..],
            raw,
        ),
    ] {
        let units = assemble(&stream, &[(0, stream.len())]);
        let frame = &units[2].frames()[index];
        assert_eq!(
            (frame.stream_id(), frame.header().xlayer_id()),
            (1 - index as u8, index as u8)
        );
        let coded = decode(&units);
        let shown = decode_mode(&units, OutputMode::Display);
        assert_eq!(coded.len(), 5);
        assert_eq!(shown.len(), 5);
        for (i, (a, b)) in coded.iter().zip(&shown).enumerate() {
            if i == 3 + index {
                assert_eq!(format!("{:x}", Sha256::digest(visible_bytes(a))), raw);
                assert_eq!(format!("{:x}", Sha256::digest(visible_bytes(b))), expected);
            } else {
                assert_eq!(visible_bytes(a), visible_bytes(b));
            }
        }
        assert_eq!(frame.film_grain_offset(), Some(offset));
        assert_eq!(
            frame.film_grain_obu().unwrap().encode_to_vec().unwrap(),
            original
        );
        assert_eq!(&stream[offset..offset + original.len()], original);
    }

    // The physical X=0 slot belonged to the other stream before the swap.
    // Without a definition for stream 1 it cannot satisfy the new X=0 frame.
    let missing = [
        &data[..38],
        MONO_GRAIN,
        &data[38..96],
        &data[119..176],
        &x0,
        &data[188..],
    ]
    .concat();
    let mut parser = Av2TemporalAssembler::default();
    let mut offset = 0;
    for obu in Av2ObuStream::decode_exact(missing.as_slice()).unwrap().obus {
        let len = obu.encoded_len();
        parser.push(offset, obu).unwrap();
        offset += len;
    }
    assert!(matches!(
        parser.finish(),
        Err(Av2CodecError::Assembly {
            offset: 200,
            problem: Av2AssemblyError::MissingFilmGrain(0),
        })
    ));
}

#[test]
fn monochrome_auto_regression_matches_avm_without_chroma_planes() {
    verify_key(
        &single(MONO_8_SEQ, MONO_GRAIN, obu(MONO_8_KEY)),
        8,
        (64, 64),
        Av2ChromaFormat::Monochrome,
        "5849fb7855e0f004cb456a7934e48acc31561a9cb8b68511569b556c9b4c3f7b",
        "694835ced012075ff39f5355f239227677a3414bc4d2b1350d26594fcfb8cb0d",
    );
    verify_key(
        &single(MONO_10_SEQ, MONO_GRAIN, obu(MONO_10_KEY)),
        10,
        (64, 64),
        Av2ChromaFormat::Monochrome,
        "3afec707598487433daff72261952c82e9e6aebc0fa88b0f9421f772fb926cff",
        "4c4af8b2fca21f3d938c99a5bbf7ac6dfee830fe57a4e6afd1e72f3d8bdf80ac",
    );
}

// Zero y points produce an all-zero scaling LUT. With chroma scaling from
// luma, §7.21.7.5 still clips U and V, but must leave all Y values unchanged.
fn zero_scale_chroma(identity: bool) -> Vec<Av2TemporalUnit> {
    let seq = [
        0x16, 0x04, 0x80, 0x0a, 0x00, 0x19, 0xbf, 0xdf, 0xfd, 0x44, 0x1e, 0x2e, 0xe6, 0x93, 0x18,
        0xb2, 0xb1, 0x7e, 0xf4, 0xdc, 0xd1, 0x5a, 0x50,
    ];
    let fgm = [5, 0x5c, 0x20, 0xc0, 0, if identity { 0x1e } else { 0x16 }];
    let mut key = IVF[68..286].to_vec();
    key[5..7].copy_from_slice(&[0x14, 0x08]); // base_q_idx 80, V[0][32] = 247
    single(&seq, &fgm, producer(&key, 42, Some((5, 0x1234))))
}

#[test]
fn inferred_zero_chroma_scale_still_clips_to_the_selected_studio_range() {
    for (identity, max, expected) in [
        (
            true,
            235,
            "9b66574131b85a4f18578356f2f4c68b61d2e0c3cee0016d287fa962f04c2f15",
        ),
        (
            false,
            240,
            "6407b861b8eea0ebabfcfca219145145b4cc71139441b39e11729f2257c0f221",
        ),
    ] {
        let units = zero_scale_chroma(identity);
        let base = decode(&units);
        let display = decode_mode(&units, OutputMode::Display);
        assert_eq!(base[0].rows_u8(2).next().unwrap()[32], 247);
        assert_eq!(display[0].rows_u8(2).next().unwrap()[32], max);
        assert!(base[0].rows_u8(0).eq(display[0].rows_u8(0)));
        assert_eq!(
            pixel_hash(&base),
            "d2a15f54384f8a4c40eca748db10924623faf2faf90a540be5de1ed40cbafc2f"
        );
        assert_eq!(pixel_hash(&display), expected);
    }
}

// A SEF explicitly displays reference 0 at hint 1. The expected digest is
// AVM's second output, independent of the original producer's selection.
const REPEATS: &[(&[u8], &str)] = &[
    (&[6, 0x30, 0xc0, 0x0e, 0x89, 0x1a, 0x40], GRAIN_KEY), // slot 5, seed 0x1234
    (
        &[6, 0x30, 0xc0, 0x0e, 0xab, 0x3c, 0x40],
        "c4c09799c96c92e1ac3995608c150cb9e6f61c49122f32c8343c59aa94f2219d",
    ), // seed 0x5678
    (
        &[6, 0x30, 0xc0, 0x0f, 0xab, 0x3c, 0x40],
        "8b44154bdb37b00957525bc0300cf97d8df30106f671ffb815dd79442f2b3891",
    ), // slot 7
    (&[6, 0x30, 0xc0, 0x0c, 0x91, 0x11, 0x40], ORIGINAL_KEY), // slot 1, empty model
    (&[3, 0x30, 0xc0, 0x0a], ORIGINAL_KEY),                // apply_grain = 0
];

fn repeat(key: bool, sef: &[u8]) -> [Av2TemporalUnit; 2] {
    let mut parser = Av2TemporalAssembler::default();
    let first = parser
        .assemble_external_unit(
            44,
            vec![
                sequence(IVF, 173),
                obu(SHARED),
                obu(TWO),
                producer(&IVF[68..286], 42, key.then_some((5, 0x1234))),
            ],
        )
        .unwrap();
    let repeat = parser.assemble_external_unit(400, vec![obu(sef)]).unwrap();
    [first, repeat]
}

fn redisplay([first, repeat]: &[Av2TemporalUnit; 2]) -> Picture {
    let frame = &repeat.frames()[0];
    assert_eq!(frame.info().sef_order_hint, Some(1));
    let mut base = Decoder::default();
    assert_eq!(base.output_mode(), OutputMode::Reconstruction);
    let pic = base.decode_frame(first, 0).unwrap().unwrap();
    let original = pic.rows_u8(0).next().unwrap().as_ptr();
    assert_eq!(pixel_hash(std::slice::from_ref(&pic)), ORIGINAL_KEY);
    assert!(base.decode_frame(repeat, 0).unwrap().is_none());
    let grain = frame.film_grain_obu().map(|obu| {
        (
            obu.film_grain().unwrap(),
            frame.info().fgm_id.unwrap(),
            frame.info().grain_seed.unwrap(),
        )
    });
    let display = pic.into_display(grain).unwrap();
    assert_eq!(display.output_mode(), OutputMode::Display);
    assert_eq!(display.order_hint(), Some(0));
    if matches!(frame.info().fgm_id, None | Some(1)) {
        assert_eq!(display.rows_u8(0).next().unwrap().as_ptr(), original);
    }
    display
}

#[test]
fn display_accepts_grained_repeats_without_losing_its_mode_on_reset() {
    for key in [true, false] {
        let expected = if key { GRAIN_KEY } else { ORIGINAL_KEY };
        for &(sef, digest) in REPEATS {
            let units = repeat(key, sef);
            assert_eq!(pixel_hash(&[redisplay(&units)]), digest);
            let [first, repeat] = &units;
            let mut display = Decoder::new(OutputMode::Display);
            let pic = display.decode_frame(first, 0).unwrap().unwrap();
            assert_eq!(pixel_hash(&[pic]), expected);
            assert!(display.decode_frame(repeat, 0).unwrap().is_none());
            assert_eq!(display.output_mode(), OutputMode::Display);
            display.reset();
            let pic = display.decode_frame(first, 0).unwrap().unwrap();
            assert_eq!(pic.output_mode(), OutputMode::Display);
            assert_eq!(pixel_hash(&[pic]), expected);
        }
    }
}

#[test]
fn invalid_grain_bindings_and_second_applications_are_rejected() {
    let units = cropped(CROP_SEQ, SHARED, 8);
    let shared = obu(SHARED);
    let mono = obu(MONO_GRAIN);
    let selected = Some((shared.film_grain().unwrap(), 5, 0x1234));
    for (obu, slot) in [(&shared, 1), (&shared, u8::MAX), (&mono, 0)] {
        let pic = decode(&units).pop().unwrap();
        assert!(matches!(
            pic.into_display(Some((obu.film_grain().unwrap(), slot, 0x1234))),
            Err(DecodeError::InconsistentPicture)
        ));
    }
    for selection in [None, selected] {
        let display = decode(&units)
            .pop()
            .unwrap()
            .into_display(selection)
            .unwrap();
        assert!(matches!(
            display.into_display(selected),
            Err(DecodeError::InconsistentPicture)
        ));
    }
}

pub(super) fn avm_output(units: &[Av2TemporalUnit], mode: OutputMode) -> Vec<u8> {
    avm_output_for_point(units, mode, None)
}

pub(super) fn avm_output_for_point(
    units: &[Av2TemporalUnit],
    mode: OutputMode,
    point: Option<codec_av2::ops::Av2LocalOperatingPoint>,
) -> Vec<u8> {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let seq = &units[0].frames()[0].config().syntax().prefix;
    let mut ivf = IVF[..32].to_vec();
    ivf[12..14].copy_from_slice(&(seq.max_frame_width() as u16).to_le_bytes());
    ivf[14..16].copy_from_slice(&(seq.max_frame_height() as u16).to_le_bytes());
    ivf[24..28].copy_from_slice(&(units.len() as u32).to_le_bytes());
    for (index, unit) in units.iter().enumerate() {
        let mut packet = Vec::new();
        if !unit.has_explicit_delimiter() {
            packet.extend_from_slice(&IVF[44..46]);
        }
        for record in unit.obus() {
            packet.extend_from_slice(&record.obu.encode_to_vec().unwrap());
        }
        ivf.extend_from_slice(&(packet.len() as u32).to_le_bytes());
        ivf.extend_from_slice(&(index as u64).to_le_bytes());
        ivf.extend_from_slice(&packet);
    }
    let mut cmd = Command::new("avmdec");
    cmd.args(["--codec=av2", "--rawvideo", "--threads=1"])
        .arg(format!("--output-bit-depth={}", seq.bit_depth()));
    if mode == OutputMode::Reconstruction {
        cmd.arg("--skip-film-grain");
    }
    if let Some(p) = point {
        cmd.arg("--all-layers").arg(format!(
            "--select-local-ops={},{},{}",
            p.xlayer_id(),
            p.ops_id(),
            p.op_index()
        ));
    }
    let mut child = cmd
        .args(["-o", "-", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let out = std::thread::scope(|s| {
        s.spawn(move || stdin.write_all(&ivf).unwrap());
        child.wait_with_output().unwrap()
    });
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn compare_avm(units: &[Av2TemporalUnit], mode: OutputMode, pictures: &[Picture]) {
    let reference = avm_output(units, mode);
    let mut offset = 0;
    for pic in pictures {
        for bytes in visible_bytes(pic).chunks(64) {
            let end = offset + bytes.len();
            assert_eq!(
                &reference[offset..end],
                bytes,
                "{} bit {mode:?} at {offset}",
                pic.bit_depth()
            );
            offset = end;
        }
    }
    assert_eq!(offset, reference.len());
}

#[test]
#[ignore = "requires the AVM v1.0.0 avmdec reference decoder on PATH"]
fn every_visible_sample_matches_avm_in_both_modes() {
    for units in [
        reordered(8, false),
        reordered(10, false),
        cropped(CROP_SEQ, SHARED, 8),
        zero_scale_chroma(true),
        zero_scale_chroma(false),
        cropped(ODD_8_SEQ, CHROMA_ONLY, 8),
        cropped(ODD_10_SEQ, MAX_LAG, 10),
        single(MONO_8_SEQ, MONO_GRAIN, obu(MONO_8_KEY)),
        single(MONO_10_SEQ, MONO_GRAIN, obu(MONO_10_KEY)),
    ] {
        for mode in [OutputMode::Reconstruction, OutputMode::Display] {
            compare_avm(&units, mode, &ordered(&units, mode));
        }
    }
    for key in [false, true] {
        for &(sef, _) in REPEATS {
            let units = repeat(key, sef);
            let mut pictures = decode_mode(&units, OutputMode::Display);
            pictures.push(redisplay(&units));
            compare_avm(&units, OutputMode::Display, &pictures);
        }
    }
}
