use wire_codec::{
    BitDecode, BitHit, BitPos, BitWrite, InspectLabel, InspectValues, NodeStatus, SyntaxTree,
    SyntaxValue, ValueStatus, WireCodecError,
};

use crate::{adts::AdtsHeader, raw_data_block::AacCoreConfig};

use super::{sampling_frequency_index::KnownFrequencyIndex, *};

const CORE: &[u8] = &[0x17, 0x80, 0x5d, 0xc0, 0x10];
const SBR: &[u8] = &[0x2b, 0x0f, 0x80, 0x5d, 0xc0, 0x08, 0];
const PS: &[u8] = &[0xeb, 0x0f, 0x80, 0x5d, 0xc0, 0x08, 0];
const SYNC_5: &[u8] = &[0x13, 0x10, 0x56, 0xe5, 0xf8, 0x05, 0xdc, 0];
const SYNC_22: &[u8] = &[0x13, 0x10, 0x56, 0xf6, 0xf8, 0x05, 0xdc, 0x01, 0];

#[test]
fn frequency_table_agrees_with_every_index_and_both_encodings() {
    let assigned = [
        96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
        8_000, 7_350,
    ];
    for code in 0..=u8::MAX {
        let index = SamplingFrequencyIndex::try_from(code);
        if code > 15 {
            assert!(
                matches!(index, Err(AACCodecError::UnknownAACSamplingFrequencyIndex(v)) if v == code)
            );
            continue;
        }
        let index = index.unwrap();
        assert_eq!(u8::from(index), code);
        let info = index.value_info().unwrap();
        assert_eq!(
            Some(info),
            SamplingFrequencyIndex::TABLE.lookup(code.into())
        );
        // 0x17 0x90 used to be emitted for an escape without its 24-bit payload.
        let raw = [0x10 | code >> 1, 0x10 | code << 7];
        let report = AudioSpecificConfig::inspect_slice(&raw);
        let node = report
            .tree
            .find_by_path("sampling_frequency_index")
            .unwrap();
        assert_eq!(node.value_info(), Some(info));
        assert_eq!(node.span.start.to_wire_bits(), 5);
        assert_eq!(node.span.end.to_wire_bits(), 9);
        if code == 15 {
            assert!(report.parsed.is_err());
            assert_eq!(
                report
                    .tree
                    .find_by_path("sampling_frequency")
                    .unwrap()
                    .status,
                NodeStatus::Truncated
            );
            continue;
        }
        let mut asc = report.parsed.unwrap();
        let indexed = asc.sampling_frequency;
        assert_eq!(indexed.index(), index);
        assert_eq!(&asc.to_bytes().unwrap()[..], raw);
        assert!(report.tree.find_by_path("sampling_frequency").is_none());
        if let Some(&hz) = assigned.get(usize::from(code)) {
            let known = KnownFrequencyIndex::from_hz(hz).unwrap();
            assert_eq!(known.hz(), hz);
            assert_eq!(known.index(), index);
            assert_eq!(info.label, format!("{hz} Hz"));
            assert_eq!(indexed, SamplingFrequency::Indexed(known));
            let explicit = SamplingFrequency::explicit(hz).unwrap();
            assert_ne!(explicit, indexed);
            assert_eq!(explicit.as_indexed(), Some(known));
            assert_eq!(explicit.declared_hz(), indexed.declared_hz());
            asc.sampling_frequency = explicit;
            let bytes = asc.to_bytes().unwrap();
            assert_eq!(bytes.len(), raw.len() + 3);
            assert_eq!(
                AudioSpecificConfig::parse(&bytes)
                    .unwrap()
                    .sampling_frequency,
                explicit
            );
            assert_eq!(
                AdtsHeader::from_asc(&asc, 1)
                    .unwrap()
                    .sampling_frequency_index,
                known
            );
        } else {
            assert_eq!(info.status, ValueStatus::Reserved);
            assert!(matches!(indexed, SamplingFrequency::Reserved(_)));
            assert_eq!(indexed.declared_hz(), None);
            assert_eq!(asc.output_sample_rate(), None);
            assert!(AdtsHeader::from_asc(&asc, 1).is_err());
            assert!(AacCoreConfig::try_from(&asc).is_err());
        }
    }
}

#[test]
fn explicit_width_and_clock_validity_are_distinct() {
    for (hz, bytes) in [
        (0, [0x17, 0x80, 0, 0, 0x10]),
        (0xff_ffff, [0x17, 0xff, 0xff, 0xff, 0x90]),
    ] {
        let asc = AudioSpecificConfig::parse(&bytes).unwrap();
        assert_eq!(
            asc.sampling_frequency,
            SamplingFrequency::explicit(hz).unwrap()
        );
        assert_eq!(asc.sampling_frequency.declared_hz(), Some(hz));
        assert_eq!(asc.output_sample_rate(), (hz > 0).then_some(hz));
        assert_eq!(&asc.to_bytes().unwrap()[..], bytes);
        assert!(AdtsHeader::from_asc(&asc, 1).is_err());
    }
    for hz in [1 << 24, u32::MAX] {
        assert!(SamplingFrequency::explicit(hz).is_err());
    }
}

// Independent bit offsets in AudioSpecificConfig(), including two different
// extensionAudioObjectType payloads and both hierarchical wrappers.
fn explicit_vectors() -> [(&'static [u8], &'static str, usize); 5] {
    [
        (CORE, "sampling_frequency", 9),
        (SBR, "extension_sampling_frequency", 17),
        (PS, "extension_sampling_frequency", 17),
        (SYNC_5, "sync_extension_5.extension_sampling_frequency", 37),
        (
            SYNC_22,
            "sync_extension_22.extension_sampling_frequency",
            37,
        ),
    ]
}

fn check_contiguous_leaves(tree: &SyntaxTree, end: u64) {
    let mut next = 0;
    for node in &tree.nodes {
        if let Some(parent) = node.parent.and_then(|id| tree.get(id)) {
            assert!(parent.span.start <= node.span.start && node.span.end <= parent.span.end);
        }
        if node.span.effective_bits == 0
            || tree.nodes.iter().any(|other| other.parent == Some(node.id))
        {
            continue;
        }
        assert_eq!(node.span.start.to_wire_bits(), next, "{}", node.name());
        next = node.span.end.to_wire_bits();
    }
    assert_eq!(next, end);
}

#[test]
fn frequency_escape_keeps_its_input_span_and_selected_extension() {
    for (raw, path, start) in explicit_vectors() {
        let report = AudioSpecificConfig::inspect_slice(raw);
        assert!(report.tree.diagnostics.is_empty());
        let asc = report.parsed.unwrap();
        assert_eq!(asc.output_sample_rate(), Some(48_000));
        assert_eq!(&asc.to_bytes().unwrap()[..], raw);
        let mut bits = MsbBitReader::new(raw);
        let plain = AudioSpecificConfig::decode_bits(&mut bits).unwrap();
        check_contiguous_leaves(&report.tree, bits.position_bits() as u64);
        assert_eq!(plain.sampling_frequency, asc.sampling_frequency);
        assert_eq!(plain.sbr_frequency().unwrap(), asc.sbr_frequency().unwrap());
        for split in 1..raw.len() {
            let (prefix, suffix) = raw.split_at(split);
            let mut input = std::collections::VecDeque::from([suffix, prefix].concat());
            input.rotate_right(split);
            assert_eq!(input.as_slices(), (prefix, suffix));
            let segmented = AudioSpecificConfig::decode_exact(input).unwrap();
            assert_eq!(&segmented.to_bytes().unwrap()[..], raw);
        }
        let index = report.tree.find_by_path(&format!("{path}_index")).unwrap();
        let payload = report.tree.find_by_path(path).unwrap();
        assert_eq!(index.span.start.to_wire_bits(), (start - 4) as u64);
        assert_eq!(index.span.end, payload.span.start);
        assert_eq!(index.value, SyntaxValue::UInt(15));
        assert_eq!(index.value_info().unwrap().label, "Escape");
        assert_eq!(payload.span.start.to_wire_bits(), start as u64);
        assert_eq!(payload.span.effective_bits, 24);
        assert_eq!(payload.value, SyntaxValue::UInt(48_000));
        assert_eq!(payload.unit(), Some("Hz"));
        for bit in start..start + 24 {
            let pos = BitPos::new((bit / 8) as u32, (bit % 8) as u8);
            assert_eq!(report.tree.node_at_bit(pos), BitHit::Node(payload.id));
        }
    }
}

#[test]
fn short_escape_reports_only_the_available_bits_and_never_commits_a_rate() {
    for (raw, path, start) in explicit_vectors() {
        for len in start.div_ceil(8)..(start + 24).div_ceil(8) {
            let short = &raw[..len];
            let mut bits = MsbBitReader::new(short);
            let err = AudioSpecificConfig::decode_bits(&mut bits).unwrap_err();
            assert!(matches!(
                err,
                AACCodecError::Wire(WireCodecError::UnexpectedEof { .. })
            ));
            assert_eq!(bits.position_bits(), start);
            let mut reader = ByteReader::new(short);
            let plain = AudioSpecificConfig::decode(&mut reader).unwrap_err();
            let (report, suffix) =
                AudioSpecificConfig::inspect_prefix(Bytes::copy_from_slice(short));
            assert_eq!(reader.remaining(), suffix.len());
            assert_eq!(plain.to_string(), err.to_string());
            assert_eq!(report.parsed.unwrap_err().to_string(), err.to_string());
            let index = report.tree.find_by_path(&format!("{path}_index")).unwrap();
            assert_eq!(index.status, NodeStatus::Ok);
            assert_eq!(index.value_info().unwrap().label, "Escape");
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.status, NodeStatus::Truncated);
            assert_eq!(node.span.start.to_wire_bits(), start as u64);
            assert_eq!(node.span.end.to_wire_bits(), (len * 8) as u64);
            assert!(node.value_info().is_none());
            assert!(
                report
                    .tree
                    .diagnostics
                    .iter()
                    .any(|d| d.node_id == node.id && d.span == node.span)
            );
        }
    }
}

#[test]
fn reserved_extension_never_falls_back_to_the_core_clock() {
    for raw in [
        &[0x2b, 0x16, 0x88, 0][..],
        &[0x13, 0x10, 0x56, 0xe5, 0xf0],
        &[0x13, 0x10, 0x56, 0xf6, 0xe9, 0],
    ] {
        let asc = AudioSpecificConfig::parse(raw).unwrap();
        assert!(matches!(
            asc.sbr_frequency().unwrap(),
            Some(SamplingFrequency::Reserved(_))
        ));
        assert_eq!(asc.output_sample_rate(), None);
        assert!(AacCoreConfig::try_from(&asc).is_err());
        assert_eq!(&asc.to_bytes().unwrap()[..], raw);
    }
    for raw in [[0x13, 0x10, 0x56, 0xe5, 0], [0x13, 0x10, 0x56, 0xf6, 0x10]] {
        let asc = AudioSpecificConfig::parse(&raw).unwrap();
        assert_eq!(asc.sbr_frequency().unwrap(), None);
        assert_eq!(asc.output_sample_rate(), Some(24_000));
        assert_eq!(&asc.to_bytes().unwrap()[..], raw);
    }
}

fn reject_before_write(asc: AudioSpecificConfig) {
    let mut writer = MsbBitWriter::new();
    writer.write_bit(true);
    assert!(matches!(
        asc.encode_bits(&mut writer),
        Err(AACCodecError::InvalidSyntax(_))
    ));
    assert_eq!(writer.bits_written(), 1);
    assert_eq!(asc.output_sample_rate(), None);
    assert!(AdtsHeader::from_asc(&asc, 1).is_err());
    assert!(AacCoreConfig::try_from(&asc).is_err());
}

#[test]
fn outer_and_nested_extension_selectors_are_checked_before_output() {
    let five = AudioSpecificConfig::parse(SYNC_5).unwrap();
    let bsac = AudioSpecificConfig::parse(SYNC_22).unwrap();
    let mut invalid = five.clone();
    invalid.sync_extension_type = None;
    reject_before_write(invalid);
    let mut invalid = five.clone();
    invalid.sync_extension_audio_object_type = None;
    reject_before_write(invalid);
    let mut invalid = five.clone();
    invalid.sync_extension_audio_object_type5 = None;
    reject_before_write(invalid);
    let mut invalid = five.clone();
    invalid.sync_extension_audio_object_type22 = bsac.sync_extension_audio_object_type22.clone();
    reject_before_write(invalid);
    let mut invalid = five.clone();
    invalid.hierarchical_extension = AudioSpecificConfig::parse(SBR)
        .unwrap()
        .hierarchical_extension;
    reject_before_write(invalid);
    let mut invalid = five.clone();
    invalid
        .sync_extension_audio_object_type5
        .as_mut()
        .unwrap()
        .ps_present_flag = Some(false);
    reject_before_write(invalid);
    let mut invalid = five;
    let ext = invalid.sync_extension_audio_object_type5.as_mut().unwrap();
    ext.extension_sampling_frequency = None;
    ext.sync_extension_type = Some(PS_SYNC_EXTENSION_TYPE);
    ext.ps_present_flag = Some(true);
    reject_before_write(invalid);
    let mut invalid = bsac;
    invalid
        .sync_extension_audio_object_type22
        .as_mut()
        .unwrap()
        .extension_channel_configuration = 16;
    reject_before_write(invalid);
    let mut invalid = AudioSpecificConfig::parse(CORE).unwrap();
    invalid.audio_object_type = AudioObjectType::SBR;
    reject_before_write(invalid);
    let mut invalid = AudioSpecificConfig::parse(&[0x2b, 0x11, 0xd8, 0x80]).unwrap();
    assert_eq!(invalid.extension_channel_configuration, Some(2));
    invalid.extension_channel_configuration = None;
    reject_before_write(invalid);
}

#[test]
fn ssr_only_allows_the_full_frame_and_checks_typed_changes_before_writing() {
    let invalid = [0x19, 0x8c];
    let report = AudioSpecificConfig::inspect_slice(&invalid);
    let field = report.tree.find_by_path("frame_length_flag").unwrap();
    assert_eq!(field.span.start.to_wire_bits(), 13);
    assert_eq!(field.span.end.to_wire_bits(), 14);
    assert_eq!(field.status, NodeStatus::Invalid);
    assert_eq!(report.tree.diagnostics[0].node_id, field.id);
    for error in [
        AudioSpecificConfig::parse(&invalid).unwrap_err(),
        report.parsed.unwrap_err(),
    ] {
        assert!(matches!(
            error,
            AACCodecError::InvalidSyntax("AAC SSR requires frameLengthFlag = 0")
        ));
    }
    let mut asc = AudioSpecificConfig::parse(&[0x19, 0x88]).unwrap();
    assert_eq!(asc.output_samples_per_frame(), Some(1024));
    assert_eq!(&asc.to_bytes().unwrap()[..], &[0x19, 0x88]);
    let SpecificConfig::Ga(ga) = &mut asc.specific_config else {
        unreachable!()
    };
    ga.frame_length_flag = true;
    assert_eq!(asc.output_samples_per_frame(), None);
    assert_eq!(asc.output_channels(), None);
    assert!(AacCoreConfig::grammar(&asc).is_err());
    reject_before_write(asc);
}
