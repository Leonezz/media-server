//! AVM 1.0.0 --cpu-used=4 --qp=138 --enable-qm=1 --qm-min=14 --qm-max=14,
//! 32x32 with per-plane grid patterns. Replace only the indicated headers
//! and insert §5.13 OBUs. SEGMENTS uses --aq-mode=3 --deltaq-mode=0.
//! Digests cover visible, ungrained AVM planes (10-bit samples little endian).
use super::*;
use codec_av2::{
    assembly::Av2AssemblyError,
    decode::check_unit,
    errors::Av2CodecError,
    frame::{Av2FrameContext, Av2FrameInfo, Av2ReferenceSources},
};
use wire_codec::{BitHit, BitPos, SyntaxValue, WireEncode, WireInspectWith};

const PLANES_8: &[u8] = include_bytes!("../data/avm-qm-planes-8.obu");
const PLANES_10: &[u8] = include_bytes!("../data/avm-qm-planes-10.obu");
const MONO: &[u8] = include_bytes!("../data/avm-qm-mono.obu");
const SEGMENTS: &[u8] = include_bytes!("../data/avm-qm-segments.obu");
const TEMPORAL: &[u8] = include_bytes!("../data/avm-qm-temporal.obu");
const EMBEDDED: &[u8] = include_bytes!("../data/avm-qm-embedded.obu");
const STREAMS: &[u8] = include_bytes!("../data/avm-qm-streams.obu");

fn units(bytes: &[u8]) -> Vec<Av2TemporalUnit> {
    assemble(bytes, &[(0, bytes.len())])
}

fn pixels(stream: &[Av2TemporalUnit]) -> Vec<u8> {
    decode(stream)
        .iter()
        .flat_map(grain::visible_bytes)
        .collect()
}

fn external(bytes: &[u8]) -> Vec<Av2Obu> {
    Av2ObuStream::decode_exact(bytes).unwrap().obus
}

#[test]
fn selected_matrix_levels_reconstruct_the_avm_planes() {
    for (bytes, digest) in [
        (
            PLANES_8,
            "ed4c8b68f92cd81af860d7000bfe19f3d2ed5d082711bc9fe3f25daa951ad1b8",
        ),
        (
            PLANES_10,
            "78a1cb7306352af649816c4eefd3c0b4aec65c9ff1c072a1e8cb664c89f7c979",
        ),
        (
            MONO,
            "fd6178998ab5b60ba28c6229279dd6f6e8a04db42244d4594a900b360da16822",
        ),
        (
            SEGMENTS,
            "47e163b962f523d5bdfd0130d7d71e3d45d5e44991803d65e96ccde09032686a",
        ),
        (
            TEMPORAL,
            "c644b7bebb1117d1b599f7d2d84265cd427011af7e8aaaf18f51d1727422eb72",
        ),
        (
            EMBEDDED,
            "39345b0c2ca703b056e696a9f822b48fa90d16e5bc92c9e6f6ac1fea57205e32",
        ),
        // avmdec --num-streams=2, X0 and X1 outputs in stream order.
        (
            STREAMS,
            "427eda82cceeed31ae5a306a1be8ff800894bf30dd02e662c1315d18b7f4b8f8",
        ),
    ] {
        let stream = units(bytes);
        for unit in &stream {
            check_unit(unit).unwrap();
            for source in unit.obus() {
                let end = source.offset + source.obu.encoded_len();
                assert_eq!(
                    source.obu.encode_to_vec().unwrap(),
                    &bytes[source.offset..end]
                );
            }
        }
        assert_eq!(format!("{:x}", Sha256::digest(pixels(&stream))), digest);
    }
}

#[test]
fn externally_bound_planes_are_available_at_random_access_without_inline_obus() {
    for bytes in [PLANES_8, PLANES_10] {
        // A sequence header and three independent definitions. The frame
        // selects Y=14, U=13, V=12, using the same tile in both paths.
        let mut assembler = Av2TemporalAssembler::default();
        assembler
            .install_external_parameters(2, &external(&bytes[2..122]))
            .unwrap();
        let key = assembler
            .assemble_external_unit(122, external(&bytes[122..]))
            .unwrap();
        assert!(key.is_closed_random_access());
        assert_eq!(key.obus().len(), 1);
        let frame = &key.frames()[0];
        for (level, offset) in [(14, 15), (13, 64), (12, 93)] {
            assert!(frame.quantization_matrix_is_external(level));
            assert_eq!(frame.quantization_matrix_offset(level), Some(offset));
        }
        let expected = pixels(&units(bytes));
        assert_eq!(pixels(&[key]), expected);
        let builtins = pixels(&units(&[&bytes[..15], &bytes[122..]].concat()));
        let y = expected.len() * 2 / 3;
        for plane in [0..y, y..y + y / 4, y + y / 4..expected.len()] {
            assert_ne!(&expected[plane.clone()], &builtins[plane]);
        }
    }
}

#[test]
fn segment_index_selects_the_custom_level_and_reports_its_original_bits() {
    let stream = units(SEGMENTS);
    let mut refs = Av2ReferenceSources::default();
    refs.observe(&stream[0].frames()[0], true, 0).unwrap();
    let state = refs.snapshot().restore();
    let frame = &stream[1].frames()[0];
    let context = Av2FrameContext {
        header: frame.header(),
        sequence: frame.config().sequence(),
        multi_frame: None,
        references: Some(&state),
        first_picture_in_tu: true,
    };
    let record = &stream[1].obus()[frame.obu_range().start];
    assert_eq!(record.offset, 385);
    assert_eq!(frame.quantization_matrix_offset(13), Some(25));
    let report = Av2FrameInfo::inspect_bytes_with(record.obu.payload().clone(), context);
    assert_eq!(report.parsed.unwrap(), *frame.info());
    let field = report
        .tree
        .find_by_path("frame_header_info.tools.segments.segment[0].qm_index")
        .unwrap();
    assert_eq!(field.value, SyntaxValue::UInt(2));
    assert_eq!(field.span.start, BitPos::from_total_bits(0, 100));
    assert_eq!(field.span.end, BitPos::from_total_bits(0, 102));
    assert_eq!(
        report.tree.node_at_bit(field.span.start),
        BitHit::Node(field.id)
    );
    let sets = &stream[2].frames()[0]
        .info()
        .tools
        .as_ref()
        .unwrap()
        .segments;
    assert_eq!(sets.qm_index, [0, 1, 2, 0, 1, 2, 0, 1].map(Some));

    // Like AVM, reject index 3 for a frame carrying only three sets.
    let mut parser = Av2TemporalAssembler::default();
    parser
        .assemble_external_unit(2, external(&SEGMENTS[2..383]))
        .unwrap();
    let mut invalid = SEGMENTS[385..460].to_vec();
    invalid[14] |= 4;
    assert!(matches!(
        parser.assemble_external_unit(385, external(&invalid)),
        Err(Av2CodecError::FrameHeader { offset: 385, source })
        if matches!(*source, Av2CodecError::InvalidField { field:"qm_index", value:3 })
    ));
}

#[test]
fn levels_follow_the_current_extended_stream_and_embedded_dependencies() {
    let streams = units(STREAMS);
    let pair = streams[0].frames();
    assert_eq!(pair[0].quantization_matrix_offset(14), Some(34));
    assert_eq!(pair[1].quantization_matrix_offset(14), Some(416));
    let output = pixels(&streams);
    assert_ne!(&output[..1536], &output[1536..]);

    let stream = units(EMBEDDED);
    for frame in stream[0].frames() {
        assert_eq!(frame.quantization_matrix_offset(14), Some(26));
    }
    let output = pixels(&stream);
    assert_eq!(&output[..1536], &output[1536..]);
    // Clear the one M1 -> M0 edge while leaving M1's own edge in place.
    let mut isolated = EMBEDDED.to_vec();
    isolated[10] &= !0x20;
    assert!(matches!(
        Av2TemporalAssembler::default().assemble_external_unit(2, external(&isolated[2..])),
        Err(Av2CodecError::Assembly {
            offset: 385,
            problem: Av2AssemblyError::QuantizationMatrixLayer(14)
        })
    ));
}

// Another T1 inter frame from the same encode, prefixed with a T1
// reset of level 14. Hold its tile and both pre-roll frames constant.
// The second pre-roll picture has the same visible bytes in every case.
fn preroll_cases() -> [(Vec<u8>, usize, &'static str); 3] {
    let target = include_bytes!("../data/avm-qm-preroll.obu");
    let no_reset = &target[7..];
    [
        // Inherit the key's T0 definition without a T1 replacement.
        (
            [&TEMPORAL[..386], &TEMPORAL[415..489], no_reset].concat(),
            26,
            "dfeae121513c4f1cef4e1dee704e7944066c69bab2f02eed36c5aa2888b85ac9",
        ),
        // The preceding T1 picture installed a different matrix in that slot.
        (
            [&TEMPORAL[..489], no_reset].concat(),
            386,
            "96eb1b30740ad1533e0249bc3ee38f88955b93dc5458770db7d81215a553d22a",
        ),
        (
            [&TEMPORAL[..487], target].concat(),
            489,
            "b436dd046ac21e2c37cf7a400649be0af46385ad751669166e2740212e72a443",
        ),
    ]
}

#[test]
fn first_picture_after_preroll_uses_the_last_bound_matrix() {
    let mut decoder = Decoder::default();
    let mut previous = None;
    for (bytes, offset, digest) in preroll_cases() {
        let stream = units(&bytes);
        let target = &stream[2];
        assert_eq!(
            target.frames()[0].quantization_matrix_offset(14),
            Some(offset)
        );
        let prefix = stream[..2]
            .iter()
            .map(|unit| grain::visible_bytes(&decoder.decode_frame(unit, 0).unwrap().unwrap()))
            .collect::<Vec<_>>();
        if let Some(prior) = previous.replace(prefix.clone()) {
            assert_eq!(prefix, prior);
        }
        let picture = decoder.decode_frame(target, 0).unwrap().unwrap();
        let bytes = grain::visible_bytes(&picture);
        assert_eq!(format!("{:x}", Sha256::digest(bytes)), digest);
    }
}

#[test]
fn replacements_defaults_and_failed_replay_do_not_share_matrix_state() {
    let stream = units(TEMPORAL);
    for (unit, (offset, custom)) in stream.iter().zip([(26, true), (386, true), (489, false)]) {
        let frame = &unit.frames()[0];
        assert_eq!(frame.quantization_matrix_offset(14), Some(offset));
        assert_eq!(frame.quantization_matrix(14).is_some(), custom);
    }
    let mut decoder = Decoder::default();
    let mut render = |i: usize| {
        decoder
            .decode_frame(&stream[i], 0)
            .map(|frame| grain::visible_bytes(&frame.unwrap()))
    };
    let key = render(0).unwrap();
    let delta = render(1).unwrap();
    assert!(matches!(render(1), Err(DecodeError::MissingReference)));
    assert!(matches!(render(2), Err(DecodeError::MissingReference)));
    assert_eq!(render(0).unwrap(), key);
    assert_eq!(render(1).unwrap(), delta);
    let last = render(2).unwrap();
    let mut reset = TEMPORAL.to_vec();
    reset[489..494].copy_from_slice(&[4, 0x58, 0, 1, 0x80]);
    assert_eq!(pixels(&units(&reset)), [key, delta, last].concat());

    // The third frame at T0 must not borrow the preceding T1 update.
    let mut parser = Av2TemporalAssembler::default();
    parser
        .assemble_external_unit(2, external(&TEMPORAL[2..384]))
        .unwrap();
    parser
        .assemble_external_unit(386, external(&TEMPORAL[386..487]))
        .unwrap();
    assert!(matches!(
        parser.assemble_external_unit(489, external(&TEMPORAL[494..])),
        Err(Av2CodecError::Assembly {
            offset: 489,
            problem: Av2AssemblyError::QuantizationMatrixLayer(14)
        })
    ));
}

#[test]
#[ignore = "requires the AVM v1.0.0 avmdec reference decoder on PATH"]
fn custom_matrix_pictures_match_avm() {
    let preroll = preroll_cases();
    for bytes in [PLANES_8, PLANES_10, MONO, SEGMENTS, TEMPORAL, EMBEDDED]
        .into_iter()
        .chain(preroll.iter().map(|(bytes, _, _)| bytes.as_slice()))
    {
        let stream = units(bytes);
        let avm = grain::avm_output(&stream, OutputMode::Reconstruction);
        assert_eq!(pixels(&stream), avm);
    }
}
