#![cfg(feature = "decode")]

use codec_av2::{
    assembly::{Av2TemporalAssembler, Av2TemporalUnit},
    decode::{DecodeError, Decoder, OutputMode, Picture},
    obu::{Av2Obu, Av2ObuStream},
    seq::Av2ChromaFormat,
};
use sha2::{Digest, Sha256};
use wire_codec::WireDecode;

const IVF: &[u8] = include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf");

fn assemble(bytes: &[u8], ranges: &[(usize, usize)]) -> Vec<Av2TemporalUnit> {
    let mut parser = Av2TemporalAssembler::default();
    let mut units = Vec::new();
    for &(mut offset, end) in ranges {
        let stream = Av2ObuStream::decode_exact(&bytes[offset..end]).unwrap();
        for obu in stream.obus {
            let n = obu.encoded_len();
            units.extend(parser.push(offset, obu).unwrap());
            offset += n;
        }
        assert_eq!(offset, end);
    }
    units.extend(parser.finish().unwrap());
    units
}

fn without_hashes(data: &[u8]) -> Vec<u8> {
    use wire_codec::WireEncode;

    // The only metadata in these fixtures is the raw frame hash.
    let mut stream = Av2ObuStream::decode_exact(data).unwrap();
    stream.obus.retain(|obu| obu.metadata().is_none());
    stream.encode_to_vec().unwrap()
}

fn pixel_hash(pictures: &[Picture]) -> String {
    let mut hash = Sha256::new();
    for_each_chunk(pictures, |bytes| hash.update(bytes));
    format!("{:x}", hash.finalize())
}

fn for_each_chunk(pictures: &[Picture], mut consume: impl FnMut(&[u8])) {
    for pic in pictures {
        assert_eq!(pic.chroma_format(), Av2ChromaFormat::Yuv420);
        let (width, height) = pic.size();
        for pl in 0..3 {
            let scale = if pl == 0 { 1 } else { 2 };
            let mut lines = 0;
            if pic.bit_depth() == 8 {
                assert_eq!(pic.rows_u16(pl).count(), 0);
                for row in pic.rows_u8(pl) {
                    assert_eq!(row.len(), width as usize / scale);
                    consume(row);
                    lines += 1;
                }
            } else {
                assert_eq!(pic.bit_depth(), 10);
                assert_eq!(pic.rows_u8(pl).count(), 0);
                for row in pic.rows_u16(pl) {
                    assert_eq!(row.len(), width as usize / scale);
                    for sample in row {
                        consume(&sample.to_le_bytes());
                    }
                    lines += 1;
                }
            }
            assert_eq!(lines, height as usize / scale);
        }
    }
}

fn decode(units: &[Av2TemporalUnit]) -> Vec<Picture> {
    decode_mode(units, OutputMode::Reconstruction)
}

fn decode_mode(units: &[Av2TemporalUnit], mode: OutputMode) -> Vec<Picture> {
    let mut decoder = Decoder::new(mode);
    units
        .iter()
        .flat_map(|u| (0..u.frames().len()).map(move |i| (u, i)))
        .filter_map(|(u, i)| decoder.decode_frame(u, i).unwrap())
        .collect()
}

#[test]
fn block_map_budget_is_separate_from_reference_and_display_state() {
    use codec_av2::decode::block_map::BlockMapError;

    let units = assemble(IVF, &[(44, 286), (298, 551)]);
    let expected = pixel_hash(&decode(&units));
    for budget in [0, 1, 2048, 1 << 20] {
        let mut decoder = Decoder::default();
        let first = decoder
            .decode_frame_with_blocks(&units[0], 0, budget)
            .unwrap()
            .unwrap();
        if budget < 1 << 20 {
            assert!(matches!(first.blocks, Err(BlockMapError::BudgetExceeded)));
        } else {
            let map = first.blocks.unwrap();
            assert!(map.retained_bytes() <= budget);
            assert_eq!(map.at(0, 0).unwrap().q_index, 58);
        }
        let second = decoder
            .decode_frame_with_blocks(&units[1], 0, 1 << 20)
            .unwrap()
            .unwrap();
        let map = second.blocks.unwrap();
        assert_eq!(map.blocks().len(), 4);
        assert_eq!(map.at(64, 64).unwrap().references[0].unwrap().slot, 0);
        let third = decoder.decode_frame(&units[2], 0).unwrap().unwrap();
        assert_eq!(
            pixel_hash(&[first.picture, second.picture, third]),
            expected
        );
    }
}

#[test]
fn block_capture_does_not_attach_a_previous_leaf_to_tip_or_show_existing() {
    use codec_av2::{assembly::Av2Output, decode::block_map::BlockMapError};

    let (mut tips, mut repeats) = (0, 0);
    for source in [
        include_bytes!("data/avm-alpha-overlay.obu").as_slice(),
        include_bytes!("data/avm-mlayer-edge.obu").as_slice(),
    ] {
        let units = assemble(source, &[(0, source.len())]);
        let mut decoder = Decoder::default();
        let mut captured = Vec::new();
        for unit in &units {
            for (index, frame) in unit.frames().iter().enumerate() {
                let result = decoder
                    .decode_frame_with_blocks(unit, index, 1 << 20)
                    .unwrap();
                if frame.output() == Av2Output::ShowExisting {
                    assert!(result.is_none());
                    repeats += 1;
                    continue;
                }
                let observed = result.unwrap();
                if frame.header().obu_type.is_tip_frame() {
                    assert!(matches!(observed.blocks, Err(BlockMapError::Unsupported)));
                    tips += 1;
                } else {
                    assert!(!observed.blocks.unwrap().blocks().is_empty());
                }
                captured.push(observed.picture);
            }
        }
        let expected = decode(&units);
        assert_eq!(captured.len(), expected.len());
        for (actual, plain) in captured.iter().zip(&expected) {
            assert_eq!(grain::visible_bytes(actual), grain::visible_bytes(plain));
        }
    }
    assert!(tips > 0 && repeats > 0);
}

#[path = "decode/bridge.rs"]
mod bridge;

#[path = "decode/bru.rs"]
mod bru;

#[path = "decode/chroma.rs"]
mod chroma;

#[path = "decode/grain.rs"]
mod grain;

#[path = "decode/hash.rs"]
mod hash;

#[path = "decode/leading.rs"]
mod leading;

#[path = "decode/mfh.rs"]
mod mfh;

#[path = "decode/mlayer.rs"]
mod mlayer;

#[path = "decode/multistream.rs"]
mod multistream;

#[path = "decode/quantization.rs"]
mod quantization;

#[path = "decode/switch.rs"]
mod switch;

#[path = "decode/temporal.rs"]
mod temporal;

#[path = "decode/tile_filters.rs"]
mod tile_filters;

#[test]
fn multi_frame_defaults_match_reference_pixels_without_altering_source_records() {
    use wire_codec::WireEncode;

    for (name, bytes, digest) in mfh::cases() {
        let units = assemble(&bytes, &[(0, bytes.len())]);
        let pictures = decode(&units);
        assert_eq!(pictures.len(), units.len(), "{name}");
        assert_eq!(pixel_hash(&pictures), digest, "{name}");
        let original: Vec<_> = units
            .iter()
            .flat_map(|unit| unit.obus())
            .flat_map(|record| record.obu.encode_to_vec().unwrap())
            .collect();
        assert_eq!(original, bytes, "{name}");
    }
}

#[test]
fn failed_multi_frame_tile_drops_backend_state_until_a_clean_restart() {
    let (_, bytes, hash) = mfh::cases()
        .into_iter()
        .find(|case| case.0 == "video-reuse")
        .unwrap();
    let clean = assemble(&bytes, &[(0, bytes.len())]);
    // Keep valid OBU boundaries and all syntax, but truncate the second
    // tile's entropy data on the delta frame.
    let mut broken = bytes;
    assert_eq!(broken[177], 18);
    broken[177] -= 3;
    broken.truncate(broken.len() - 3);
    let damaged = assemble(&broken, &[(0, broken.len())]);
    let mut decoder = Decoder::default();
    decoder.decode_frame(&damaged[0], 0).unwrap().unwrap();
    assert!(matches!(
        decoder.decode_frame(&damaged[1], 0),
        Err(DecodeError::Backend(_))
    ));
    assert!(matches!(
        decoder.decode_frame(&damaged[1], 0),
        Err(DecodeError::MissingReference)
    ));
    let pictures: Vec<_> = clean
        .iter()
        .map(|unit| decoder.decode_frame(unit, 0).unwrap().unwrap())
        .collect();
    assert_eq!(pixel_hash(&pictures), hash);
}

#[test]
#[ignore = "requires the AVM v1.0.0 avmdec reference decoder on PATH"]
fn multi_frame_defaults_match_every_avm_output_sample() {
    for (name, bytes, digest) in mfh::cases() {
        let units = assemble(&bytes, &[(0, bytes.len())]);
        let reference = grain::avm_output(&units, OutputMode::Reconstruction);
        assert_eq!(
            format!("{:x}", Sha256::digest(&reference)),
            digest,
            "{name}"
        );
        let mut offset = 0;
        for_each_chunk(&decode(&units), |row| {
            let end = offset + row.len();
            assert_eq!(reference.get(offset..end), Some(row), "{name} at {offset}");
            offset = end;
        });
        assert_eq!(offset, reference.len(), "{name}");
    }
}

#[test]
fn declarations_are_applied_at_activation_not_in_transmission_order() {
    // Another sequence declared but never selected. Independently decoded
    // by AVM with the same three pictures as the unmodified source.
    let other = [
        0x16, 0x04, 0x40, 0x02, 0x80, 0x06, 0x6f, 0xf7, 0xd5, 0x10, 0x78, 0xbb, 0x9a, 0x4c, 0x62,
        0xca, 0xc5, 0xfb, 0xd3, 0x73, 0x45, 0x68, 0x40,
    ];
    let expected = pixel_hash(&decode(&assemble(IVF, &[(44, 286), (298, 551)])));
    for bytes in [
        [&IVF[44..68], &other, &IVF[68..286], &IVF[298..]].concat(),
        [
            &IVF[44..286],
            &IVF[298..300],
            &other,
            &IVF[46..68],
            &IVF[300..],
        ]
        .concat(),
        [
            &IVF[44..68],
            &[3, 0x60, 0x60, 0x34],
            &IVF[68..286],
            &IVF[298..],
        ]
        .concat(),
    ] {
        let stream = assemble(&bytes, &[(0, bytes.len())]);
        assert_eq!(pixel_hash(&decode(&stream)), expected);
    }
}

#[test]
fn repeated_sequence_padding_does_not_restart_dependent_frames() {
    use wire_codec::WireEncode;

    let original = &IVF[46..68];
    let mut padded = original.to_vec();
    padded[0] += 2;
    padded.extend([0, 0]);
    for (first, second) in [(original, &padded[..]), (&padded[..], original)] {
        let td = &IVF[44..46];
        let key = &IVF[68..286];
        let bytes = [td, first, second, key, td, first, &IVF[300..]].concat();
        let stream = assemble(&bytes, &[(0, bytes.len())]);
        let offset = td.len() + first.len();
        let next = offset + second.len() + key.len() + td.len();
        for (unit, at, raw) in [
            (&stream[0], offset, second),
            (&stream[1], next, first),
            (&stream[2], next, first),
        ] {
            let selected = unit.config().unwrap();
            assert_eq!(selected.sequence_offset(), at);
            assert_eq!(selected.sequence().encode_to_vec().unwrap(), raw);
            assert!(selected.same_decoder_config(stream[0].config().unwrap()));
        }
        for mode in [OutputMode::Reconstruction, OutputMode::Display] {
            let (ids, samples) = mlayer::rendered(&stream, mode);
            assert_eq!(ids, [0, 2, 1]);
            // AVM v1.0.0 --all-layers --rawvideo
            assert_eq!(
                format!("{:x}", Sha256::digest(samples)),
                "690eb0e77a4fa7811711cec21bac9980a44bec70eb4724a131598876d8055ba0"
            );
        }
    }
}

#[test]
fn external_multi_frame_header_can_first_be_used_on_a_later_delta() {
    let mut parser = Av2TemporalAssembler::default();
    parser
        .install_external_parameters(
            600,
            &[
                Av2Obu::decode_exact(&IVF[46..68]).unwrap(),
                Av2Obu::decode_exact(&[2, 0x0c, 0xc2][..]).unwrap(),
            ],
        )
        .unwrap();
    let last = [
        0x12, 0x1c, 0xac, 0x04, 0xc7, 0x19, 0xe0, 0x78, 0x28, 0x82, 0x00, 0xc0, 0x66, 0x03, 0xbb,
        0x12, 0x87, 0x27, 0x80,
    ];
    let units = [(68, &IVF[68..286]), (300, &IVF[300..530]), (532, &last)].map(|(offset, data)| {
        parser
            .assemble_external_unit(offset, vec![Av2Obu::decode_exact(data).unwrap()])
            .unwrap()
    });
    assert!(units[0].config().unwrap().multi_frame().is_none());
    assert!(units[2].config().unwrap().multi_frame_is_external());
    assert_eq!(
        pixel_hash(&decode(&units)),
        "f1c32be1ef086c85001cc88ed2bf78a50948c8ec89a625cfb2dd8947f52f0219"
    );
}

#[test]
fn show_existing_with_a_new_order_hint_does_not_reconstruct_twice() {
    let bytes = [&IVF[44..286], &[1, 8, 3, 0x30, 0xc0, 0x0c]].concat();
    let stream = assemble(&bytes, &[(0, bytes.len())]);
    assert_eq!(stream.len(), 2);
    assert_eq!(stream[1].frames()[0].info().sef_order_hint, Some(1));
    let mut decoder = Decoder::default();
    assert!(decoder.decode_frame(&stream[0], 0).unwrap().is_some());
    assert!(decoder.decode_frame(&stream[1], 0).unwrap().is_none());
}

#[test]
fn raw_and_external_configuration_reconstruct_the_same_producers() {
    let raw = assemble(IVF, &[(44, 286), (298, 551)]);
    let mut parser = Av2TemporalAssembler::default();
    parser
        .install_external_parameters(600, &[Av2Obu::decode_exact(&IVF[46..68]).unwrap()])
        .unwrap();
    let external: Vec<_> = [(68, 286), (300, 530), (532, 551)]
        .into_iter()
        .map(|(i, end)| {
            parser
                .assemble_external_unit(i, vec![Av2Obu::decode_exact(&IVF[i..end]).unwrap()])
                .unwrap()
        })
        .collect();
    for stream in [raw, external] {
        let mut pictures = decode(&stream);
        assert_eq!(
            pictures.iter().map(|p| p.order_hint()).collect::<Vec<_>>(),
            [Some(0), Some(2), Some(1)]
        );
        assert_eq!(
            pixel_hash(&pictures),
            "f1c32be1ef086c85001cc88ed2bf78a50948c8ec89a625cfb2dd8947f52f0219"
        );
        pictures.sort_by_key(Picture::order_hint);
        assert_eq!(
            pixel_hash(&pictures),
            "690eb0e77a4fa7811711cec21bac9980a44bec70eb4724a131598876d8055ba0"
        );
    }
}

#[test]
fn skipped_or_independently_reassembled_units_cannot_reuse_decoder_state() {
    let a = assemble(IVF, &[(44, 286), (298, 551)]);
    let b = assemble(IVF, &[(44, 286), (298, 551)]);
    let mut d = Decoder::default();
    d.decode_frame(&a[0], 0).unwrap();
    assert!(matches!(
        d.decode_frame(&a[2], 0),
        Err(DecodeError::MissingReference)
    ));
    assert!(matches!(
        d.decode_frame(&a[1], 0),
        Err(DecodeError::MissingReference)
    ));
    d.decode_frame(&a[0], 0).unwrap();
    assert!(matches!(
        d.decode_frame(&b[1], 0),
        Err(DecodeError::MissingReference)
    ));
    for unit in &b {
        d.decode_frame(unit, 0).unwrap();
    }
    d.reset();
    assert!(matches!(
        d.decode_frame(&b[1], 0),
        Err(DecodeError::MissingReference)
    ));
}

// Independent AVM v1.0.0 rawvideo output, byte-for-byte equal to the SVT-AV2
// v0.1 reconstructions. Source planes use synthetic moving 16x16 (Y) and
// 8x8 (Cb,Cr) squares, 30 Hz, preset 5, CRF 120, single worker. The region
// boundaries below exclude IVF headers, never used to split a temporal unit.
fn reconstructed(bytes: &'static [u8], records: &[(usize, usize)], count: usize, digest: &str) {
    let mut pictures = decode(&assemble(bytes, records));
    assert_eq!(pictures.len(), count);
    pictures.sort_by_key(Picture::order_hint);
    assert_eq!(pixel_hash(&pictures), digest);
}

struct PartialEdge {
    data: &'static [u8],
    depth: u8,
    size: (u32, u32),
    count: usize,
    digest: &'static str,
}

// AVM v1.0.0, 4:2:0. The first two are M0 extractions from the scalable
// encoder, the last is an avmenc 10-bit moving pattern (QP 138, lag 0).
// A block at column zero straddles the right edge, leaving only the
// immediate above neighbour for mrl_index or skip_txfm (§5.20.4).
const PARTIAL_EDGE: &[PartialEdge] = &[
    PartialEdge {
        data: include_bytes!("data/avm-edge-24x24.obu"),
        depth: 8,
        size: (24, 24),
        count: 1,
        digest: "d5f2fa92803956c85e51dc8c9b2818715d0d88925d8eaa8063cc03d6afae500f",
    },
    PartialEdge {
        data: include_bytes!("data/avm-edge-48x32.obu"),
        depth: 8,
        size: (48, 32),
        count: 2,
        digest: "2aadcd817ee5a9177488ce98d77a09e44728eb347a7863d6bb9ede9b3c72ac6b",
    },
    PartialEdge {
        data: include_bytes!("data/avm-edge-24x48-10.obu"),
        depth: 10,
        size: (24, 48),
        count: 3,
        digest: "30ed80b3d19d991787155c648791a538b7c461cca2cbe04556aeeac7a783b879",
    },
];

#[test]
fn partial_edge_blocks_count_each_available_neighbour_once() {
    for case in PARTIAL_EDGE {
        let pictures = decode(&assemble(case.data, &[(0, case.data.len())]));
        assert_eq!(pictures.len(), case.count);
        for p in &pictures {
            assert_eq!(p.size(), case.size);
            assert_eq!(p.bit_depth(), case.depth);
        }
        assert_eq!(pixel_hash(&pictures), case.digest, "{:?}", case.size);
    }
}

#[test]
#[ignore = "requires the AVM v1.0.0 avmdec reference decoder on PATH"]
fn partial_edge_blocks_match_avm() {
    for case in PARTIAL_EDGE {
        let units = assemble(case.data, &[(0, case.data.len())]);
        let bytes = grain::avm_output(&units, OutputMode::Reconstruction);
        assert_eq!(
            format!("{:x}", Sha256::digest(&bytes)),
            case.digest,
            "{:?}",
            case.size
        );
        let mut got = Vec::new();
        for_each_chunk(&decode(&units), |row| got.extend_from_slice(row));
        assert_eq!(got, bytes, "{:?}", case.size);
    }
}

#[test]
fn single_ten_bit_key() {
    reconstructed(
        include_bytes!("data/ten-bit.ivf"),
        &[(44, 324)],
        1,
        "4418ef3ea51389016c24bfd87a06d47430c485b610784779d799677a95d94f4a",
    );
}

#[test]
fn reordered_twelve_frames_in_seven_records() {
    reconstructed(
        include_bytes!("data/reordered.ivf"),
        &[
            (44, 452),
            (464, 3315),
            (3327, 4345),
            (4357, 6268),
            (6280, 7206),
            (7218, 9292),
            (9304, 10434),
        ],
        12,
        "e76dab7215723360db7591ee6b70d8887ac66bd92b5eeb574add90e49db6d3a1",
    );
}

#[test]
fn reordered_ten_bit_frames() {
    reconstructed(
        include_bytes!("data/reordered-ten-bit.ivf"),
        &[(44, 969), (981, 4780), (4792, 6118)],
        5,
        "9c6122fbd3d37d26205bee648136b9601e0e1a87122da54d98f1b1daf9216457",
    );
}

#[test]
fn wide_frames() {
    reconstructed(
        include_bytes!("data/wide.ivf"),
        &[(44, 2921), (2933, 14020)],
        3,
        "fc099d166acce0d15560c46f68a655ed49bc9a329dcd16c6483665c5bb5c7533",
    );
}

#[test]
fn two_separate_tile_groups_match_the_same_avm_frame_in_one_obu() {
    // Same AVM source and settings as avm-tiles, with --num-tile-groups=2.
    let units = assemble(
        include_bytes!("data/avm-tile-groups.ivf"),
        &[(44, 2422), (2434, 2962), (2974, 3174)],
    );
    assert_eq!(units.len(), 3);
    for unit in &units {
        let frame = &unit.frames()[0];
        assert_eq!(frame.info().tile_groups.len(), 2);
        assert_eq!(frame.continuations().len(), 1);
        assert!(frame.info().has_all_tiles());
    }
    assert_eq!(
        pixel_hash(&decode(&units)),
        "95639e0b8e97e1d5fcb31706907b806ed980acd0a429aa0e67662f444d0c78e9"
    );
}

#[test]
fn avm_two_tile_columns_reconstruct_both_sides_of_the_boundary() {
    // AVM 1.0.0, 512x256 moving squares, 30 Hz, --lag-in-frames=0
    // --cpu-used=9 --tile-columns=1 --end-usage=q --qp=120.
    let units = assemble(
        include_bytes!("data/avm-tiles.ivf"),
        &[(44, 2419), (2431, 2957), (2969, 3168)],
    );
    assert_eq!(units.len(), 3);
    for unit in &units {
        let [frame] = unit.frames() else {
            panic!("expected one coded picture per temporal unit")
        };
        let info = frame.info();
        assert!(info.has_all_tiles());
        assert_eq!(info.tile_info.as_ref().unwrap().grid().tile_count(), 2);
    }
    let pictures = decode(&units);
    assert_eq!(
        pixel_hash(&pictures),
        "95639e0b8e97e1d5fcb31706907b806ed980acd0a429aa0e67662f444d0c78e9"
    );
}

// AVM v1.0.0, keyframe filtering with overlay. The same synthetic YUV
// source as reordered.ivf. avmdec outputs twelve images from thirteen
// reconstructions. A hidden key and its overlay both have order hint zero.
#[test]
fn multiple_producers_in_one_temporal_unit_have_distinct_decoder_positions() {
    let bytes = include_bytes!("data/avm-overlay.ivf");
    let ranges = &[
        (44, 343),
        (355, 604),
        (616, 631),
        (643, 689),
        (701, 765),
        (777, 806),
        (818, 860),
        (872, 905),
    ];
    let units = assemble(bytes, ranges);
    assert_eq!(units[0].frames().len(), 2);
    assert_eq!(
        units[0].frames()[0].output(),
        codec_av2::assembly::Av2Output::NotOutput
    );
    let mut pictures = decode(&units);
    assert_eq!(pictures.len(), 13);
    pictures.remove(0);
    pictures.sort_by_key(Picture::order_hint);
    assert_eq!(
        pixel_hash(&pictures),
        "056c227d3ed206aee6650bb809bfbe5600db822d62e24e34247b9411a54226d0"
    );
    let mut d = Decoder::default();
    let other = assemble(bytes, ranges);
    for (u, i) in [(&units[1], 0), (&other[0], 1)] {
        d.decode_frame(&units[0], 0).unwrap();
        assert!(matches!(
            d.decode_frame(u, i),
            Err(DecodeError::MissingReference)
        ));
        assert!(matches!(
            d.decode_frame(&units[0], 1),
            Err(DecodeError::MissingReference)
        ));
    }
    d.decode_frame(&units[0], 0).unwrap();
    assert!(d.decode_frame(&units[0].clone(), 1).unwrap().is_some());
}

// AVM v1.0.0, 128 × 96 monochrome, lossless, 16 frames of lookahead.
// The second TU contains three hidden producers before the displayed one.
// Its second hidden frame (POC 5) exercises §5.20.7.10 tip_mode in 4:0:0.
#[test]
fn monochrome_tip_and_sef_match_avm_in_presentation_order() {
    use codec_av2::{
        assembly::Av2Output,
        frame::{Av2FrameSources, Av2ReferenceSources},
    };
    let source = include_bytes!("data/avm-alpha-overlay.obu");
    let units = assemble(source, &[(0, source.len())]);
    assert_eq!(units.len(), 12);
    assert_eq!(units[1].frames().len(), 4);
    let hidden = &units[1].frames()[1];
    assert_eq!(hidden.output(), Av2Output::NotOutput);
    assert_eq!(hidden.info().order_hint, Some(5));
    assert!(hidden.info().prediction.unwrap().tip_frame_mode);
    for mode in [OutputMode::Reconstruction, OutputMode::Display] {
        let mut decoder = Decoder::new(mode);
        let mut slots = Av2ReferenceSources::default();
        let mut pictures = Vec::new();
        let mut digest = Sha256::new();
        let mut repeats = Vec::new();
        for (t, unit) in units.iter().enumerate() {
            let mut display = None;
            for (i, frame) in unit.frames().iter().enumerate() {
                let id = pictures.len();
                let selection = slots.observe(frame, i == 0, id).unwrap();
                let picture = decoder.decode_frame(unit, i).unwrap();
                let shown = match (selection, picture) {
                    (Av2FrameSources::ShowExisting(source), None) => {
                        assert_eq!(frame.output(), Av2Output::ShowExisting);
                        repeats.push(t);
                        source
                    }
                    (Av2FrameSources::References(_), Some(pic)) => {
                        pictures.push(pic);
                        if frame.output() == Av2Output::NotOutput {
                            continue;
                        }
                        assert_eq!(frame.output(), Av2Output::Immediate);
                        id
                    }
                    _ => panic!("unexpected producer in TU {t}, instruction {i}"),
                };
                assert!(display.replace(shown).is_none());
            }
            let pic = &pictures[display.unwrap()];
            assert_eq!(pic.size(), (128, 96));
            assert_eq!(pic.chroma_format(), Av2ChromaFormat::Monochrome);
            assert_eq!(pic.bit_depth(), 8);
            assert_eq!(pic.order_hint(), Some(t as u16));
            for row in pic.rows_u8(0) {
                digest.update(row);
            }
        }
        assert_eq!(pictures.len(), 12);
        assert_eq!(repeats, [2, 5, 8, 11]);
        assert_eq!(
            format!("{:x}", digest.finalize()),
            "13d65f48e32005b559c716c11a0e1e13786340f9a9f22f50437e40498802469d"
        );
    }
}
