use super::*;
use crate::{
    adts::AdtsHeader,
    mpeg4_configuration::{
        audio_specific_config::sampling_frequency_index::KnownFrequencyIndex,
        program_config_element::ObjectType,
    },
    raw_data_block::Speaker::*,
};

fn element(b: &mut MsbBitWriter, id: u64, tag: u64, output: u64) {
    put(b, 3, id);
    put(b, 4, tag);
    if id == 1 {
        put(b, 1, 0);
    }
    for i in 0..=u64::from(id == 1) {
        put(b, 8, 144 + 4 * (output + i));
        put(b, 11, 2);
        put(b, 4, 1);
        put(b, 5, 1);
        put(b, 4, 0);
        put(b, 5, 16);
    }
}

fn verify(config: AacCoreConfig, bytes: Bytes) {
    let mut decoder = Decoder::new(config);
    let n = decoder.channels();
    let out = decoder.decode_inspected(bytes.clone()).unwrap();
    check_tree(&out.tree.unwrap(), bytes.len());
    assert_eq!(out.channels.len(), n);
    for (i, ch) in out.channels.iter().enumerate() {
        assert_eq!(usize::from(ch.channel), i);
        assert_eq!(usize::from(ch.global_gain), 144 + 4 * i);
        assert_eq!(out.pcm[n * 256 + i], out.pcm[n * 256] * (1 << i) as f32);
    }
}

#[test]
fn indexed_layouts_follow_their_element_sequence_not_the_channel_count() {
    for (layout, slots, expected) in [
        (
            7,
            &[(0, 2), (1, 6), (1, 0), (1, 4), (3, 3)][..],
            &[
                FrontLeft,
                FrontRight,
                FrontCenter,
                Lfe,
                BackLeft,
                BackRight,
                FrontLeftOfCenter,
                FrontRightOfCenter,
            ][..],
        ),
        (
            11,
            &[(0, 2), (1, 0), (1, 5), (0, 4), (3, 3)],
            &[
                FrontLeft,
                FrontRight,
                FrontCenter,
                Lfe,
                BackCenter,
                SideLeft,
                SideRight,
            ],
        ),
        (
            12,
            &[(0, 2), (1, 0), (1, 6), (1, 4), (3, 3)],
            &[
                FrontLeft,
                FrontRight,
                FrontCenter,
                Lfe,
                BackLeft,
                BackRight,
                SideLeft,
                SideRight,
            ],
        ),
        (
            13,
            &[
                (0, 2),
                (1, 6),
                (1, 0),
                (1, 9),
                (1, 4),
                (0, 8),
                (3, 3),
                (3, 18),
                (0, 14),
                (1, 12),
                (1, 19),
                (0, 11),
                (1, 15),
                (0, 17),
                (0, 21),
                (1, 22),
            ],
            &[
                FrontLeft,
                FrontRight,
                FrontCenter,
                Lfe,
                BackLeft,
                BackRight,
                FrontLeftOfCenter,
                FrontRightOfCenter,
                BackCenter,
                SideLeft,
                SideRight,
                TopCenter,
                TopFrontLeft,
                TopFrontRight,
                TopFrontCenter,
                TopBackLeft,
                TopBackRight,
                TopBackCenter,
                Lfe2,
                TopSideLeft,
                TopSideRight,
                BottomFrontCenter,
                BottomFrontLeft,
                BottomFrontRight,
            ],
        ),
        (
            14,
            &[(0, 2), (1, 0), (1, 4), (3, 3), (1, 6)],
            &[
                FrontLeft,
                FrontRight,
                FrontCenter,
                Lfe,
                BackLeft,
                BackRight,
                TopFrontLeft,
                TopFrontRight,
            ],
        ),
    ] {
        let cfg = config(layout, false);
        assert_eq!(cfg.layout(), layout);
        assert_eq!(cfg.speakers(), expected);
        let mut b = MsbBitWriter::new();
        let mut tags = [0; 4];
        for &(id, output) in slots {
            element(&mut b, id, tags[id as usize], output);
            tags[id as usize] += 1;
        }
        let bytes = finish(b);
        verify(cfg, bytes.clone());
        assert!(matches!(
            Decoder::new(config(6, false)).decode(bytes),
            Err(DecodeError::Layout { channels: 6, .. })
        ));
        let excessive = Bytes::from(vec![0; expected.len() * 768 + 1]);
        assert!(
            matches!(Decoder::new(cfg).decode(excessive), Err(DecodeError::FrameSize{limit,..}) if limit==expected.len()*768)
        );
    }
}

fn program(profile: ObjectType, front: &[(bool, u8)], side: &[(bool, u8)]) -> MsbBitWriter {
    let mut b = MsbBitWriter::new();
    put(&mut b, 3, 5); // ID_PCE
    for (width, value) in [
        (4, 0),
        (2, u64::from(u8::from(profile))),
        (4, 3),
        (4, front.len() as u64),
        (4, side.len() as u64),
        (4, 0),
        (2, 0),
        (3, 0),
        (4, 0),
        (3, 0),
    ] {
        put(&mut b, width, value);
    }
    for &(pair, tag) in front.iter().chain(side) {
        put(&mut b, 1, u64::from(pair));
        put(&mut b, 4, u64::from(tag));
    }
    b.byte_align_zero();
    put(&mut b, 8, 2);
    put(&mut b, 16, 0xcafe);
    b
}

const HEADER: AdtsHeader = AdtsHeader {
    id: false,
    protection_absent: true,
    profile: 1,
    sampling_frequency_index: KnownFrequencyIndex::F48000,
    private_bit: false,
    channel_configuration: 0,
    original_copy: false,
    home: false,
    copyright_identification_bit: false,
    copyright_identification_start: false,
    aac_frame_length: 0,
    adts_buffer_fullness: 2047,
    number_of_raw_data_blocks_in_frame: 0,
};

#[test]
fn in_band_program_is_realigned_for_asc_and_routes_by_tag_across_blocks() {
    let mut b = program(ObjectType::AACLC, &[(false, 2), (true, 5)], &[(true, 9)]);
    // Deliberately send the side CPE before the front CPE.
    element(&mut b, 1, 9, 3);
    element(&mut b, 0, 2, 2);
    element(&mut b, 1, 5, 0);
    let data = finish(b);
    assert_eq!(HEADER.audio_specific_config(), None);
    let asc = HEADER
        .audio_specific_config_with_pce(&data)
        .unwrap()
        .unwrap();
    let report = AudioSpecificConfig::inspect_slice(&asc);
    let plain = AudioSpecificConfig::parse(&asc).unwrap();
    let parsed = report.parsed.unwrap();
    assert_eq!(plain.to_bytes().unwrap().as_ref(), asc);
    assert_eq!(parsed.core_channels(), Some(5));
    let cfg = AacCoreConfig::try_from(&parsed).unwrap();
    assert_eq!(cfg.layout(), 0);
    assert_eq!(
        cfg.speakers(),
        [FrontLeft, FrontRight, FrontCenter, SideLeft, SideRight]
    );
    let path = "program_config_element.front_channel_elements[1].tag_select";
    let node = report.tree.find_by_path(path).unwrap();
    assert_eq!(node.value, SyntaxValue::UInt(5));
    assert_eq!(node.span.start, BitPos::new(7, 0));
    let tree = Decoder::new(cfg).inspect(data.clone()).tree;
    let node = tree.find_by_path(path).unwrap();
    assert_eq!(node.span.start, BitPos::new(5, 3));
    assert_eq!(node.span.wire_bits(), 4);
    assert_eq!(tree.node_at_bit(BitPos::new(5, 6)), BitHit::Node(node.id));
    let comment = tree
        .find_by_path("comment_field_data[1].comment_byte")
        .unwrap();
    assert_eq!(comment.value, SyntaxValue::UInt(0xfe));
    let following = data.slice(comment.span.byte_range().end..);
    assert!(
        HEADER
            .audio_specific_config_with_pce(&following)
            .unwrap()
            .is_none()
    );
    verify(cfg, data);
    verify(cfg, following);
}

#[test]
fn non_lc_profiles_require_matching_program_types_in_the_asc_and_raw_block() {
    for profile in [ObjectType::AACMain, ObjectType::AACSSR, ObjectType::AACLTP] {
        check_program_profile(profile);
    }
}

fn check_program_profile(profile: ObjectType) {
    let block = |profile| {
        let mut b = program(profile, &[(false, 2)], &[]);
        element(&mut b, 0, 2, 0);
        finish(b)
    };
    let data = block(profile);
    let header = AdtsHeader {
        profile: u8::from(profile),
        ..HEADER
    };
    let asc = header
        .audio_specific_config_with_pce(&data)
        .unwrap()
        .unwrap();
    let mut config = AudioSpecificConfig::parse(&asc).unwrap();
    let reader = RawInspector::try_new(&config).unwrap();
    let report = reader.inspect(data.clone());
    report.parsed.unwrap();
    check_tree(&report.tree, data.len());
    let mismatch = reader.inspect(block(ObjectType::AACLC));
    assert!(matches!(
        mismatch.parsed,
        Err(DecodeError::Config(AacCoreConfigError::Profile))
    ));
    let node = mismatch
        .tree
        .find_by_path("program_config_element.object_type")
        .unwrap();
    assert_eq!(node.status, NodeStatus::Invalid);
    assert_eq!(node.span.start.to_wire_bits(), 7);
    assert_eq!(mismatch.tree.diagnostics[0].span, node.span);
    let crate::mpeg4_configuration::audio_specific_config::SpecificConfig::Ga(ga) =
        &mut config.specific_config
    else {
        unreachable!()
    };
    ga.program_config_element.as_mut().unwrap().object_type = ObjectType::AACLC;
    assert!(matches!(
        RawInspector::try_new(&config),
        Err(AacCoreConfigError::Profile)
    ));
}

#[test]
fn reject_unroutable_or_repeated_program_channels() {
    for (front, side) in [
        (&[][..], &[][..]),
        (&[(false, 4), (false, 4)], &[]),
        (&[(true, 0)], &[(true, 0)]),
        (&[(true, 0), (false, 1)], &[]),
        (&[(true, 0)], &[(false, 3)]),
    ] {
        let data = finish(program(ObjectType::AACLC, front, side));
        let asc = HEADER
            .audio_specific_config_with_pce(&data)
            .unwrap()
            .unwrap();
        let parsed = AudioSpecificConfig::parse(&asc).unwrap();
        assert_eq!(
            AacCoreConfig::try_from(&parsed),
            Err(AacCoreConfigError::Channels(0))
        );
    }
    let expected = finish(program(ObjectType::AACLC, &[(false, 7), (false, 6)], &[]));
    for len in 0..expected.len() - 1 {
        assert!(
            HEADER
                .audio_specific_config_with_pce(&expected[..len])
                .is_err()
        );
    }
    let asc = HEADER
        .audio_specific_config_with_pce(&expected)
        .unwrap()
        .unwrap();
    let mut decoder = Decoder::try_new(&AudioSpecificConfig::parse(&asc).unwrap()).unwrap();
    let mut duplicate = MsbBitWriter::new();
    element(&mut duplicate, 0, 7, 0);
    element(&mut duplicate, 0, 7, 1);
    assert!(matches!(
        decoder.decode(finish(duplicate)),
        Err(DecodeError::Invalid {
            field: "element_instance_tag",
            ..
        })
    ));
    let mut unknown = MsbBitWriter::new();
    element(&mut unknown, 0, 0, 0);
    assert!(matches!(
        decoder.decode(finish(unknown)),
        Err(DecodeError::Layout { channels: 2, .. })
    ));
}

#[test]
fn an_lfe_rejects_prediction_at_the_presence_bit() {
    for profile in [0x09, 0x19, 0x21] {
        check_lfe_prediction(profile);
    }
}

fn check_lfe_prediction(profile: u8) {
    let config = AudioSpecificConfig::parse(&[profile, 0xb0]).unwrap();
    let mut reader = RawInspector::try_new(&config).unwrap();
    for predicted in [false, true] {
        let mut b = MsbBitWriter::new();
        element(&mut b, 0, 0, 2);
        element(&mut b, 1, 0, 0);
        element(&mut b, 1, 1, 4);
        // 44 + 82 + 82 bits to the LFE. A silent long window with no bands.
        put(&mut b, 3, 3);
        put(&mut b, 4, 0);
        put(&mut b, 8, 100);
        put(&mut b, 10, 0);
        put(&mut b, 1, u64::from(predicted));
        if predicted {
            put(&mut b, 1, 0);
        }
        put(&mut b, 3, 0);
        let data = finish(b);
        let report = reader.inspect(data.clone());
        if predicted {
            for err in [
                report.parsed.unwrap_err(),
                reader.advance(data).unwrap_err(),
            ] {
                assert!(matches!(
                    err,
                    DecodeError::Invalid {
                        field: "predictor_data_present",
                        bit: 233,
                        value: 1
                    }
                ));
            }
            assert_eq!(report.tree.diagnostics[0].span.start.to_wire_bits(), 233);
            assert_eq!(report.tree.diagnostics[0].span.wire_bits(), 1);
        } else {
            check_tree(&report.tree, data.len());
            reader.advance(data).unwrap();
            assert_eq!(report.parsed.unwrap().channels.len(), 6);
        }
    }
}

#[test]
fn an_ltp_program_can_only_declare_an_independently_switched_cce() {
    use wire_codec::BitEncode;
    let header = AdtsHeader {
        profile: u8::from(ObjectType::AACLTP),
        ..HEADER
    };
    // Mono program, CCE tag 0. is_ind_sw is bit 42 of the raw block.
    let mut data = [
        0xa1, 0x98, 0x80, 0, 0x40, 0x20, 0, 0x01, 0x68, 0, 0x80, 0x21, 0x04, 0, 0x2d, 0, 0x10,
        0x04, 0x70,
    ];
    let bytes = header
        .audio_specific_config_with_pce(&data)
        .unwrap()
        .unwrap();
    let mut config = AudioSpecificConfig::parse(&bytes).unwrap();
    let reader = RawInspector::try_new(&config).unwrap();
    let report = reader.inspect(Bytes::copy_from_slice(&data));
    check_tree(&report.tree, data.len());
    assert_eq!(
        report.parsed.unwrap().coupling[0].point,
        CouplingPoint::TimeDomain
    );
    data[5] = 0;
    assert!(header.audio_specific_config_with_pce(&data).is_err());
    let report = reader.inspect(Bytes::copy_from_slice(&data));
    assert!(matches!(report.parsed, Err(DecodeError::Program(_))));
    let node = report
        .tree
        .find_by_path("valid_cc_elements[0].is_ind_sw")
        .unwrap();
    assert_eq!(node.status, NodeStatus::Invalid);
    assert_eq!(node.span.start.to_wire_bits(), 42);
    assert_eq!(node.span.wire_bits(), 1);
    assert_eq!(report.tree.diagnostics[0].span, node.span);
    let crate::mpeg4_configuration::audio_specific_config::SpecificConfig::Ga(ga) =
        &mut config.specific_config
    else {
        unreachable!()
    };
    let pce = ga.program_config_element.as_mut().unwrap();
    pce.valid_cc_elements[0].is_ind_sw = false;
    let mut writer = MsbBitWriter::new();
    put(&mut writer, 3, 5);
    assert!(pce.encode_bits(&mut writer).is_err());
    assert_eq!(writer.bits_written(), 3);
    assert!(matches!(
        RawInspector::try_new(&config),
        Err(AacCoreConfigError::Profile)
    ));
}
