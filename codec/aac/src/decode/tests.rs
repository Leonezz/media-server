mod adts;
mod coupling;
mod extensions;
mod ld_sbr;
mod prediction;
mod routing;
mod spatial;
mod ssr;

use std::{collections::VecDeque, f64::consts::PI};

use wire_codec::{
    BitHit, BitPos, BitWrite, FieldRole, MsbBitWriter, NodeStatus, SyntaxValue, WireDecode,
    WireInspect,
};

use super::*;
use crate::raw_data_block::RawDataBlockUnit;

// Table 4.A.2, tuple index 67 (10000) is (+1, 0, 0, 0). A single
// long sine window, global gain 180, one band, no tools or deltas.
const SINGLE: &[u8] = &[0x01, 0x68, 0x00, 0x84, 0x21, 0x0e];

fn reader(header: &[u8]) -> RawInspector {
    RawInspector::try_new(&AudioSpecificConfig::parse(header).unwrap()).unwrap()
}

fn parse(inspector: &RawInspector, data: Bytes) -> Result<RawDataBlock, DecodeError> {
    let mut source = ByteReader::from_bytes(data);
    let block = RawDataBlock::decode_wire_with(&mut source, inspector)?;
    assert_eq!(source.remaining(), 0);
    Ok(block)
}

fn check_raw(inspector: &RawInspector, data: &'static [u8]) -> RawDataBlock {
    let bytes = Bytes::from_static(data);
    let plain = parse(inspector, bytes.clone()).unwrap();
    let report = inspector.inspect(bytes);
    check_tree(&report.tree, data.len());
    let block = report.parsed.unwrap();
    assert_eq!(plain.channels, block.channels);
    block
}

fn config(layout: u8, small: bool) -> AacCoreConfig {
    let asc =
        AudioSpecificConfig::parse(&[0x11, 0x80 | layout << 3 | u8::from(small) << 2]).unwrap();
    AacCoreConfig::try_from(&asc).unwrap()
}

fn put(b: &mut MsbBitWriter, width: u32, value: u64) {
    b.write_bits(width, value).unwrap();
}

fn finish(mut bits: MsbBitWriter) -> Bytes {
    put(&mut bits, 3, 7);
    bits.byte_align_zero();
    bits.into_bytes()
}

fn check_tree(tree: &SyntaxTree, len: usize) {
    assert!(!tree.is_partial());
    check_physical_coverage(tree, len);
}

fn check_physical_coverage(tree: &SyntaxTree, len: usize) {
    assert!(!tree.output_budget_exhausted && !tree.has_omitted_ranges());
    assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
    assert!(tree.nodes.iter().all(|n| n.status == NodeStatus::Ok));
    check_node_ranges(tree, len);
}

fn check_node_ranges(tree: &SyntaxTree, len: usize) {
    assert_eq!(tree.root().unwrap().span.byte_range(), 0..len);
    let mut next = vec![None; tree.nodes.len()];
    for node in &tree.nodes {
        if node.role() == FieldRole::Computed {
            assert_eq!(node.span.wire_bits(), 0);
            continue;
        }
        if let Some(parent) = node.parent {
            let i = parent.0 as usize;
            let span = tree.nodes[i].span;
            assert_eq!(
                next[i].unwrap_or(span.start),
                node.span.start,
                "{}",
                tree.node_path(node.id)
            );
            assert!(node.span.end <= span.end);
            next[i] = Some(node.span.end);
        }
    }
    for (node, end) in tree.nodes.iter().zip(next) {
        if let Some(end) = end {
            assert_eq!(node.span.end, end, "{}", tree.node_path(node.id));
        }
    }
}

#[test]
fn contextual_expansion_uses_the_original_bytes_and_covers_each_field() {
    let bytes = Bytes::from_static(SINGLE);
    let preview = RawDataBlockUnit::inspect_bytes(bytes.clone());
    assert_eq!(
        preview.parsed.unwrap(),
        RawDataBlockUnit::decode_exact(bytes.clone()).unwrap()
    );
    let mut decoder = Decoder::new(config(1, false));
    let traced = decoder.decode_inspected(bytes.clone()).unwrap();
    let plain = Decoder::new(config(1, false))
        .decode(bytes.clone())
        .unwrap();
    assert_eq!(traced.pcm, plain.pcm);
    assert_eq!(traced.channels, plain.channels);
    assert_eq!(
        traced.pcm,
        Decoder::new(config(1, false)).decode_pcm(bytes).unwrap()
    );
    let channel = &plain.channels[0];
    assert_eq!(plain.first_element, "SCE");
    assert_eq!(channel.header_bits, 0..7);
    assert_eq!(channel.bits, 7..44);
    assert_eq!(channel.bands[0].scale_bits, 35..36);
    assert_eq!(channel.bands[0].bits, 39..44);
    assert_eq!(channel.bands[0].lines, 0..4);
    assert_eq!(&channel.quantized[..4], &[1, 0, 0, 0]);
    assert_eq!(channel.spectrum[0], 2f32.powi(20));
    assert_eq!(channel.bands[0].energy, 2f32.powi(40));
    assert!(plain.tree.is_none());
    let tree = traced.tree.unwrap();
    check_tree(&tree, SINGLE.len());
    check_tree(&preview.tree, SINGLE.len());
    let shallow = preview.tree.find_by_path("elements").unwrap();
    let deep = tree.find_by_path("elements").unwrap();
    assert!(RawDataBlockUnit::is_contextual(shallow));
    assert!(RawDataBlockUnit::is_contextual(deep));
    assert_eq!(shallow.span, deep.span);
    for (path, start, end, value) in [
        ("element[0].id_syn_ele", 0, 3, 0),
        ("individual_channel_stream[0].global_gain", 7, 15, 180),
        ("ics_info.max_sfb", 19, 25, 1),
        ("section[0].sect_cb", 26, 30, 1),
        ("sfb[0].hcod_sf", 35, 36, 0),
        ("window[0].tuple[0].codeword", 39, 44, 16),
        ("element[1].id_syn_ele", 44, 47, 7),
        ("byte_alignment", 47, 48, 0),
    ] {
        let field = tree.find_by_path(path).unwrap_or_else(|| panic!("{path}"));
        assert_eq!(field.span.start.to_wire_bits(), start, "{path}");
        assert_eq!(field.span.end.to_wire_bits(), end);
        assert_eq!(field.value, SyntaxValue::UInt(value));
        for i in start..end {
            assert_eq!(
                tree.node_at_bit(BitPos::from_total_bits(0, i as usize)),
                BitHit::Node(field.id)
            );
        }
    }
    assert_eq!(
        tree.find_by_path("tuple[0].w").unwrap().value,
        SyntaxValue::Int(1)
    );
    // Semantic metadata, value tables, and computed field derivations.
    let id = tree.find_by_path("element[0].id_syn_ele").unwrap();
    assert_eq!(id.value_info().unwrap().label, "SCE");
    assert!(
        id.semantics()
            .refs()
            .any(|r| r.citation() == "ISO/IEC 14496-3 §4.4.2.1")
    );
    let win_seq = tree.find_by_path("ics_info.window_sequence").unwrap();
    assert_eq!(win_seq.value_info().unwrap().label, "ONLY_LONG");
    let win_shape = tree.find_by_path("ics_info.window_shape").unwrap();
    assert_eq!(win_shape.value_info().unwrap().label, "Sine");
    for (path, unit, expected_clause) in [
        (
            "section[0].sect_start",
            Some("bands"),
            "ISO/IEC 14496-3 §4.6.3",
        ),
        (
            "section[0].sect_end",
            Some("bands"),
            "ISO/IEC 14496-3 §4.6.3",
        ),
        (
            "scale_factor_data.group[0].sfb[0].scalefactor",
            None,
            "ISO/IEC 14496-3 §4.6.3",
        ),
        (
            "spectral_data.group[0].sfb[0].codebook",
            None,
            "ISO/IEC 14496-3 §4.6.3",
        ),
        ("tuple[0].w", None, "ISO/IEC 14496-3 §4.6.3"),
    ] {
        let computed = tree.find_by_path(path).unwrap_or_else(|| panic!("{path}"));
        assert_eq!(computed.role(), FieldRole::Computed, "{path}");
        assert!(computed.desc.semantics.summary.is_some(), "{path}");
        assert_eq!(computed.desc.unit, unit, "{path}");
        assert!(
            computed
                .semantics()
                .refs()
                .any(|r| r.citation() == expected_clause),
            "{path}"
        );
    }
    let first = tree.find_by_path("window[0].first_line").unwrap();
    assert_eq!(first.role(), FieldRole::Computed);
    assert_eq!(
        first.value,
        SyntaxValue::UInt(channel.bands[0].lines.start as u64)
    );
    assert_eq!(first.desc.unit, Some("lines"));
    assert_eq!(
        first.desc.semantics.citation_policy,
        wire_codec::CitationPolicy::Local
    );
    assert!(first.desc.semantics.summary.is_some());
    assert!(first.semantics().refs().next().is_none());
    let code = tree.find_by_path("tuple[0].codeword").unwrap();
    assert_eq!(&SINGLE[code.span.byte_range()], &[0x21, 0x0e]);
}

#[test]
fn malformed_fields_and_truncation_are_local_and_do_not_advance_history() {
    let cfg = config(1, false);
    let bytes = Bytes::from_static(SINGLE);
    let mut decoder = Decoder::new(cfg);
    let first = decoder.decode(bytes.clone()).unwrap();
    for len in 0..bytes.len() {
        let prefix = bytes.slice(..len);
        let plain = decoder.decode(prefix.clone()).unwrap_err();
        let report = RawDataBlock::inspect_bytes_with(prefix, cfg);
        assert!(matches!(
            plain,
            DecodeError::Wire(WireCodecError::UnexpectedEof { .. })
        ));
        assert_eq!(report.parsed.unwrap_err().to_string(), plain.to_string());
        assert!(!report.tree.diagnostics.is_empty());
        assert!(
            report
                .tree
                .nodes
                .iter()
                .any(|n| n.status == NodeStatus::Truncated && n.span.end == BitPos::from_byte(len))
        );
        if len == 5 {
            let code = report.tree.find_by_path("tuple[0].codeword").unwrap();
            assert_eq!(code.status, NodeStatus::Truncated);
            assert_eq!(code.span.start, BitPos::new(4, 7));
            assert_eq!(
                report.tree.find_by_path("global_gain").unwrap().value,
                SyntaxValue::UInt(180)
            );
        }
    }
    for (bad, path, bit) in [
        (vec![1, 0x69, 0, 0x84, 0x21, 0x0e], "ics_reserved_bit", 15),
        (vec![1, 0x68, 0, 0xb0, 0x21, 0x0e], "sect_cb", 26),
        (vec![1, 0x68, 0, 0x84, 1, 0x0e], "sect_len_incr", 30),
        (vec![1, 0x68, 0, 0x84, 0x21, 0x0e, 1], "trailing_data", 48),
    ] {
        let report = RawDataBlock::inspect_bytes_with(bad.clone().into(), cfg);
        assert!(matches!(report.parsed, Err(DecodeError::Invalid { bit: at, .. }) if at == bit));
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid, "{path}");
        assert_eq!(node.span.start.to_wire_bits(), bit as u64);
        assert_ne!(report.tree.diagnostics.len(), 0);
        assert!(
            matches!(decoder.decode_pcm(bad.into()), Err(DecodeError::Invalid { bit: at, .. }) if at == bit)
        );
    }
    assert!(matches!(
        decoder.decode(vec![0; 769].into()),
        Err(DecodeError::FrameSize {
            bytes: 769,
            limit: 768
        })
    ));
    let second = decoder.decode(bytes).unwrap();
    assert_eq!(
        second.channels[0].overlap,
        &first.channels[0].windowed[1024..]
    );
}

#[test]
fn segmented_input_keeps_the_same_prefix_codes_and_boundaries() {
    for i in 0..=SINGLE.len() {
        let mut queue = VecDeque::with_capacity(SINGLE.len());
        queue.resize(SINGLE.len() - i, 0u8);
        queue.extend(&SINGLE[..i]);
        queue.drain(..SINGLE.len() - i);
        queue.extend(&SINGLE[i..]);
        let mut cursor = ByteReader::new(queue);
        let decoded = RawDataBlock::decode_wire_with(&mut cursor, config(1, false)).unwrap();
        assert_eq!(cursor.remaining(), 0);
        assert_eq!(decoded.channels[0].bands[0].bits, 39..44);
        assert_eq!(decoded.channels[0].quantized[0], 1);
    }
}

#[test]
fn analytic_single_line_matches_both_long_transforms_and_overlap() {
    for small in [false, true] {
        let mut decoder = Decoder::new(config(1, small));
        let n = decoder.samples_per_frame();
        assert_eq!(n, if small { 960 } else { 1024 });
        let bytes = Bytes::from_static(SINGLE);
        let first = decoder.decode(bytes.clone()).unwrap();
        let second = decoder.decode_pcm(bytes.clone()).unwrap();
        let ch = &first.channels[0];
        for i in 0..2 * n {
            let angle = (i as f64 + 0.5) * PI / (2 * n) as f64;
            let transform = (angle + PI * 0.25).cos() * 32. / n as f64;
            let windowed = transform * angle.sin();
            assert!(
                (f64::from(ch.imdct[i]) - transform).abs() < 3e-9,
                "line {i}"
            );
            assert!((f64::from(ch.windowed[i]) - windowed).abs() < 5e-9);
            if i < n {
                assert_eq!(first.pcm[i], ch.windowed[i]);
                assert_eq!(second[i], ch.windowed[i] + ch.windowed[i + n]);
            }
        }
        decoder.reset();
        assert_eq!(decoder.decode_pcm(bytes).unwrap(), first.pcm);
    }
}

// The same single spectral line as SINGLE in a configured LD SCE.
// Tag, gain, long-window ICS, one band, no tools, tuple 67 and padding.
// There is no 3-bit syntactic element ID before the tag or terminator.
const LD_SINE: [u8; 6] = [0x0b, 0x40, 0x04, 0x21, 0x08, 0];
const LD_LOW_OVERLAP: [u8; 6] = [0x0b, 0x41, 0x04, 0x21, 0x08, 0];

#[test]
fn low_overlap_support_and_selector_survive_pcm_preroll() {
    for (byte, n) in [(0x89, 512), (0x8d, 480)] {
        let asc = AudioSpecificConfig::parse(&[0xb9, byte, 0]).unwrap();
        let config = AacCoreConfig::try_from(&asc).unwrap();
        let mut decoder = Decoder::tracking_windows(config);
        let sine = Bytes::from_static(&LD_SINE);
        let low = Bytes::from_static(&LD_LOW_OVERLAP);
        let cold = decoder.decode(low.clone()).unwrap();
        let first = &cold.channels[0].windows[0];
        assert_eq!(first.samples, 0..3 * n / 8);
        assert_eq!(
            first.current,
            [WindowInput {
                inputs_back: 0,
                bits: 13..16
            }]
        );
        assert!(first.previous.is_empty());
        let excerpt = Decoder::tracking_windows(config)
            .with_initial_sine_window()
            .decode(low)
            .unwrap();
        assert_eq!(excerpt.channels[0].windows[0].samples, 0..n);
        decoder.reset();
        decoder
            .decode_pcm(Bytes::from_static(&LD_LOW_OVERLAP))
            .unwrap();
        let decoded = decoder.decode(sine.clone()).unwrap();
        let ch = &decoded.channels[0];
        let [lead, ramp, rest] = ch.windows.as_slice() else {
            panic!("expected three low-overlap intervals");
        };
        assert_eq!(lead.samples, 0..3 * n / 8);
        assert_eq!(ramp.samples, 3 * n / 8..5 * n / 8);
        assert_eq!(rest.samples, 5 * n / 8..n);
        let shape = WindowInput {
            inputs_back: 1,
            bits: 15..16,
        };
        assert_eq!(
            lead.current,
            [
                WindowInput {
                    inputs_back: 0,
                    bits: 13..15
                },
                shape.clone()
            ]
        );
        for window in [ramp, rest] {
            assert!(window.current.contains(&shape));
            assert!(window.current.contains(&WindowInput {
                inputs_back: 0,
                bits: ch.bits.clone()
            }));
        }
        assert!(!lead.previous.is_empty());
        assert_eq!(lead.previous, ramp.previous);
        assert!(rest.previous.is_empty());
        assert!(ch.windowed[lead.samples.clone()].iter().all(|v| *v == 0.));
        assert!(ch.overlap[rest.samples.clone()].iter().all(|v| *v == 0.));
        decoder.reset();
        let cold = decoder.decode(sine.clone()).unwrap();
        assert!(cold.channels[0].windows[0].previous.is_empty());
        let plain = Decoder::new(config).decode(sine).unwrap();
        assert!(plain.channels[0].windows.is_empty());
        assert_eq!(cold.pcm, plain.pcm);
    }
}

#[test]
fn ld_ramps_and_shape_changes_match_the_single_line_transform() {
    for (frame_byte, n) in [(0x89, 512usize), (0x8d, 480)] {
        let asc = AudioSpecificConfig::parse(&[0xb9, frame_byte, 0]).unwrap();
        let config = AacCoreConfig::try_from(&asc).unwrap();
        assert_eq!(config.samples_per_frame(), n);
        let mut decoder = Decoder::new(config);
        let mut previous = vec![0.; n];
        let mut last_low = false;
        for low in [false, true, true, false] {
            let bytes = if low { LD_LOW_OVERLAP } else { LD_SINE };
            let decoded = decoder
                .decode_inspected(Bytes::copy_from_slice(&bytes))
                .unwrap();
            assert_eq!(decoded.profile, OutputProfile::Ld);
            assert_eq!(decoded.first_element, "SCE");
            let tree = decoded.tree.unwrap();
            check_tree(&tree, bytes.len());
            let ch = &decoded.channels[0];
            assert_eq!(ch.header_bits, 0..4);
            assert_eq!(ch.bands[0].bits, 36..41);
            assert_eq!(&ch.quantized[..4], &[1, 0, 0, 0]);
            assert!(tree.find_by_path("id_syn_ele").is_none());
            let shape = tree.find_by_path("ics_info.window_shape").unwrap();
            assert_eq!(shape.span.start, BitPos::new(1, 7));
            assert_eq!(
                shape.value_info().unwrap().label,
                if low { "LowOverlap" } else { "Sine" }
            );
            let mut tail = Vec::with_capacity(n);
            for i in 0..2 * n {
                let angle = (i as f64 + 0.5) * PI / (2 * n) as f64;
                let sample = (angle + PI * 0.25).cos() * 32. / n as f64;
                let rising = i.min(2 * n - 1 - i);
                let phase = (rising as f64 + 0.5) / n as f64;
                let low_overlap = if i < n { last_low } else { low };
                let phase = if low_overlap {
                    (4. * phase - 1.5).clamp(0., 1.)
                } else {
                    phase
                };
                let windowed = (sample * (PI * 0.5 * phase).sin()) as f32;
                assert!((ch.windowed[i] - windowed).abs() < 1e-8, "{n} {i}");
                if i < n {
                    assert!((decoded.pcm[i] - previous[i] - windowed).abs() < 2e-8);
                } else {
                    tail.push(windowed);
                }
            }
            previous = tail;
            last_low = low;
        }
    }
}

#[test]
fn ld_authoritative_config_limits_shallow_framing_and_synthesis() {
    use crate::{
        mpeg4_configuration::audio_specific_config::{
            HierarchicalExtension, SpecificConfig,
            sampling_frequency_index::{KnownFrequencyIndex, SamplingFrequency},
        },
        raw_data_block::low_delay::FirstElement,
    };
    let stereo = AudioSpecificConfig::parse(&[0xb9, 0x91, 0]).unwrap();
    assert_eq!(
        FirstElement::from_config(&stereo),
        Some(FirstElement::LdPair)
    );
    let unsupported = |asc: &AudioSpecificConfig, expected| {
        assert_eq!(AacCoreConfig::try_from(asc), Err(expected));
        assert_eq!(FirstElement::from_config(asc), None);
    };
    for layout in [0, 13, 14] {
        let mut config = stereo.clone();
        config.channel_configuration = layout;
        unsupported(&config, AacCoreConfigError::Channels(layout));
    }
    for protection in 1..=3 {
        let mut config = stereo.clone();
        config.ep_config.as_mut().unwrap().ep_config = protection;
        unsupported(&config, AacCoreConfigError::ErrorProtection);
    }
    for flag in [0x80, 0x40, 0x20] {
        let config = AudioSpecificConfig::parse(&[0xb9, 0x91, flag]).unwrap();
        unsupported(&config, AacCoreConfigError::ErrorProtection);
    }
    let mut dependent = stereo.clone();
    let SpecificConfig::Ga(ga) = &mut dependent.specific_config else {
        unreachable!()
    };
    ga.depends_on_core_coder = true;
    ga.core_coder_delay = Some(512);
    unsupported(&dependent, AacCoreConfigError::CoreCoder);
    let rate = SamplingFrequency::Indexed(KnownFrequencyIndex::F96000);
    for extension in [
        HierarchicalExtension::Sbr(rate),
        HierarchicalExtension::Ps(rate),
    ] {
        let mut config = stereo.clone();
        config.hierarchical_extension = Some(extension);
        unsupported(&config, AacCoreConfigError::Profile);
    }
    for hz in [0, 7_349, 16_001, 96_001] {
        let mut config = stereo.clone();
        config.sampling_frequency = SamplingFrequency::explicit(hz).unwrap();
        assert_eq!(
            AacCoreConfig::try_from(&config),
            Err(AacCoreConfigError::SampleRate)
        );
        assert_eq!(
            FirstElement::from_config(&config),
            Some(FirstElement::LdPair)
        );
    }
}

#[test]
fn every_indexed_low_delay_clock_selects_the_right_bands_and_tns_ceiling() {
    use crate::mpeg4_configuration::audio_specific_config::sampling_frequency_index::{
        KnownFrequencyIndex, SamplingFrequency,
    };
    for (header, raw, n) in [
        (&[0xb9, 0x89, 0][..], &LD_SINE[..], 512),
        (&[0xb9, 0x8d, 0], &LD_SINE, 480),
        (&[0xf8, 0xe6, 0x20, 0], ELD_LINE, 512),
        (&[0xf8, 0xe6, 0x30, 0], ELD_LINE, 480),
    ] {
        let mut asc = AudioSpecificConfig::parse(header).unwrap();
        for hz in [
            7_350, 8_000, 11_025, 12_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000, 64_000,
            88_200, 96_000,
        ] {
            asc.sampling_frequency =
                SamplingFrequency::Indexed(KnownFrequencyIndex::from_hz(hz).unwrap());
            let parsed = AudioSpecificConfig::parse(&asc.to_bytes().unwrap()).unwrap();
            let config = AacCoreConfig::try_from(&parsed).unwrap();
            assert_eq!(
                (config.sample_rate(), config.output_sample_rate()),
                (hz, hz)
            );
            let table = bands::Bands::new(config, false);
            let (count, last, tns) = match (n, hz) {
                (480, ..=24_000) => (30, 448, 30),
                (512, ..=24_000) => (31, 480, 31),
                (_, 32_000) => (37, n - 32, 37),
                (480, _) => (35, 432, if hz == 44_100 { 32 } else { 31 }),
                (512, _) => (36, 460, if hz == 44_100 { 32 } else { 31 }),
                _ => unreachable!(),
            };
            assert_eq!(
                (table.count(), table.offset(count - 1), table.tns_limit),
                (count, last, tns)
            );
            assert_eq!(table.offset(count), n);
            let frame = Decoder::new(config)
                .decode_inspected(Bytes::copy_from_slice(raw))
                .unwrap();
            check_tree(&frame.tree.unwrap(), raw.len());
            assert_eq!(frame.pcm.len(), n);
            assert!(frame.pcm.iter().any(|v| *v != 0.0));
            asc.sampling_frequency = SamplingFrequency::explicit(hz).unwrap();
            let explicit = AudioSpecificConfig::parse(&asc.to_bytes().unwrap()).unwrap();
            assert_eq!(AacCoreConfig::try_from(&explicit), Ok(config));
        }
    }
}

#[test]
fn ld_pair_header_and_tns_payload_use_physical_bit_offsets() {
    use crate::raw_data_block::low_delay::{BlockPrefix, FirstElement};
    use wire_codec::WireDecodeWith;
    let first = FirstElement::LdPair;
    let bytes = Bytes::from_static(&[0x28, 0x00, 0x19, 0x03, 0x20]);
    let report = BlockPrefix::inspect_bytes_with(bytes.clone(), first);
    assert_eq!(
        report.parsed.unwrap(),
        BlockPrefix::decode_with_exact(bytes.clone(), first).unwrap()
    );
    check_tree(&report.tree, bytes.len());
    for (field, from, to) in [
        ("element_instance_tag", 0, 4),
        ("common_window", 4, 5),
        ("element_data_prefix", 5, 8),
        ("coded_data", 8, 40),
    ] {
        let node = report.tree.find_by_path(field).unwrap();
        assert_eq!(node.span.start, BitPos::new(from / 8, (from % 8) as u8));
        assert_eq!(node.span.end, BitPos::new(to / 8, (to % 8) as u8));
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
    }
    // One 3-bit TNS coefficient. ER gain_control_data_present is signalled
    // between tns_data_present and the actual two-bit n_filt.
    let mut decoder = Decoder::new(
        AacCoreConfig::try_from(&AudioSpecificConfig::parse(&[0xb9, 0x89, 0]).unwrap()).unwrap(),
    );
    let tns = Bytes::from_static(&[0x0b, 0x40, 0x04, 0x21, 0x25, 0x20, 0x43, 0x00]);
    let frame = decoder.decode_inspected(tns.clone()).unwrap();
    let tree = frame.tree.unwrap();
    check_tree(&tree, tns.len());
    for (name, bit) in [
        ("tns_data_present", 2),
        ("gain_control_data_present", 3),
        ("n_filt", 4),
    ] {
        let node = tree.find_by_path(name).unwrap();
        assert_eq!(node.span.start, BitPos::new(4, bit));
        assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
    }
    assert_eq!(frame.channels[0].tns_filters[0].bits, 39..55);
    assert_eq!(frame.channels[0].bands[0].bits, 55..60);

    // Configuration 6 contains two CPEs. Duplicate pair tag 2 starts at bit 66.
    let asc = AudioSpecificConfig::parse(&[0xb9, 0xb1, 0]).unwrap();
    let result =
        Decoder::new(AacCoreConfig::try_from(&asc).unwrap()).decode_pcm(Bytes::from_static(&[
            0x36, 0x40, 0x00, 0x0a, 0x00, 0x06, 0x40, 0xc8, 0x0a, 0x00, 0x06, 0x40, 0xc8, 0x0d,
            0x90, 0x00, 0x00,
        ]));
    assert!(
        matches!(
            result,
            Err(DecodeError::Invalid {
                field: "element_instance_tag",
                bit: 66,
                ..
            })
        ),
        "{result:?}"
    );
}

#[test]
fn ld_extension_payload_precedes_byte_alignment_without_a_fill_header() {
    // FDK-AAC CBR silence with the repeating 0xA5 run shortened to one
    // byte. The first extension starts three bits into the fifth byte.
    let data = Bytes::from_static(&[0x0a, 0x00, 0x14, 0x05, 0x02, 0x14, 0xa0]);
    let asc = AudioSpecificConfig::parse(&[0xb9, 0x89, 0]).unwrap();
    let mut decoder = Decoder::try_new(&asc).unwrap();
    let frame = decoder.decode_inspected(data.clone()).unwrap();
    assert_eq!(
        frame.extensions,
        [ExtensionPayload {
            ld_spatial: None,
            extension_type: ExtensionType::FillData,
            bits: 35..51,
        }]
    );
    assert!(frame.pcm.iter().all(|v| *v == 0.));
    let tree = frame.tree.unwrap();
    check_tree(&tree, data.len());
    assert!(tree.find_by_path("fill_element").is_none());
    for (path, from, to) in [
        ("extension_type", 35, 39),
        ("fill_nibble", 39, 43),
        ("fill_byte", 43, 51),
        ("byte_alignment", 51, 56),
    ] {
        let position = |i: u32| BitPos::new(i / 8, (i % 8) as u8);
        let node = tree.find_by_path(path).unwrap();
        assert_eq!(
            (node.span.start, node.span.end),
            (position(from), position(to))
        );
        assert_eq!(tree.node_at_bit(position(to - 1)), BitHit::Node(node.id));
    }
    // A self-delimiting DRC payload can precede the final fill. Neither
    // has a FIL count or an ID, and both retain their own type field.
    let tail = Bytes::from_static(&[0x0b, 0x40, 0x04, 0x21, 0x08, 0x58, 0x00, 0x08, 0x52, 0x80]);
    let multiple = decoder.decode_inspected(tail.clone()).unwrap();
    assert_eq!(
        multiple.extensions,
        [
            ExtensionPayload {
                ld_spatial: None,
                extension_type: ExtensionType::DynamicRange,
                bits: 41..57
            },
            ExtensionPayload {
                ld_spatial: None,
                extension_type: ExtensionType::FillData,
                bits: 57..73
            },
        ]
    );
    check_tree(&multiple.tree.unwrap(), tail.len());
    for (field, bit) in [("fill_nibble", 39usize), ("fill_byte", 43)] {
        let mut bad = data.to_vec();
        bad[bit / 8] ^= 0x80 >> (bit % 8);
        let error = decoder.decode_pcm(bad.clone().into()).unwrap_err();
        let report = decoder.inspect(bad.into());
        assert_eq!(error.to_string(), report.parsed.unwrap_err().to_string());
        assert!(
            matches!(error, DecodeError::Invalid {field: name, bit: offset,..} if name == field && bit==offset)
        );
        assert_eq!(
            report.tree.find_by_path(field).unwrap().status,
            NodeStatus::Invalid
        );
    }
}

#[test]
fn unsupported_core_and_tools_take_precedence_over_a_missing_band_table() {
    use crate::mpeg4_configuration::audio_specific_config::{
        SpecificConfig, audio_object_type::AudioObjectType,
        sampling_frequency_index::SamplingFrequency,
    };
    for header in [&[0xb9, 0x91, 0][..], &[0x11, 0x90]] {
        let mut asc = AudioSpecificConfig::parse(header).unwrap();
        asc.sampling_frequency = SamplingFrequency::explicit(44_000).unwrap();
        assert_eq!(
            AacCoreConfig::try_from(&asc),
            Err(AacCoreConfigError::SampleRate)
        );
        if let Some(ep) = &mut asc.ep_config {
            ep.ep_config = 1;
            assert_eq!(
                AacCoreConfig::try_from(&asc),
                Err(AacCoreConfigError::ErrorProtection)
            );
            asc.ep_config.as_mut().unwrap().ep_config = 0;
        }
        let SpecificConfig::Ga(ga) = &mut asc.specific_config else {
            unreachable!()
        };
        ga.depends_on_core_coder = true;
        ga.core_coder_delay = Some(512);
        assert_eq!(
            AacCoreConfig::try_from(&asc),
            Err(AacCoreConfigError::CoreCoder)
        );
        asc.audio_object_type = AudioObjectType::ERAACLTP;
        assert_eq!(
            AacCoreConfig::try_from(&asc),
            Err(AacCoreConfigError::Profile)
        );
    }
}

#[test]
fn ld_tail_budget_preserves_field_starts_and_reserved_extension_codes() {
    use wire_codec::ValueStatus;
    // Pair consumes exactly 40 bits. A complete trailing octet is an
    // extension, while the seven residual bits after LD_SINE are not.
    let stereo = AudioSpecificConfig::parse(&[0xb9, 0x91, 0]).unwrap();
    let mut pair = Decoder::try_new(&stereo).unwrap();
    let mut data = vec![0x28, 0, 0x19, 3, 0x20];
    for has_fill in [false, true] {
        if has_fill {
            data.push(0x10);
        }
        let frame = pair.decode_inspected(data.clone().into()).unwrap();
        let tree = frame.tree.unwrap();
        check_tree(&tree, data.len());
        assert!(tree.find_by_path("byte_alignment").is_none());
        assert_eq!(frame.extensions.len(), usize::from(has_fill));
        if has_fill {
            assert_eq!(frame.extensions[0].extension_type, ExtensionType::FillData);
            assert_eq!(frame.extensions[0].bits, 40..48);
        }
    }
    let mono = AudioSpecificConfig::parse(&[0xb9, 0x89, 0]).unwrap();
    let mut decoder = Decoder::try_new(&mono).unwrap();
    let frame = decoder
        .decode_inspected(Bytes::from_static(&LD_SINE))
        .unwrap();
    assert!(frame.extensions.is_empty());
    assert_eq!(
        frame
            .tree
            .unwrap()
            .find_by_path("byte_alignment")
            .unwrap()
            .span
            .wire_bits(),
        7
    );
    let append = |octet: u8| {
        let mut bytes = LD_SINE.to_vec();
        bytes[5] |= octet >> 1;
        bytes.push(octet << 7);
        Bytes::from(bytes)
    };
    for (octet, signal, field, bit) in [
        (0xb8, "pce_tag_present", "pce_instance_tag", 46),
        (0xb4, "excluded_chns_present", "exclude_mask", 47),
        (0xb2, "drc_bands_present", "drc_band_incr", 48),
        (0xb1, "prog_ref_level_present", "prog_ref_level", 49),
    ] {
        let bytes = append(octet);
        let report = decoder.inspect(bytes.clone());
        let error = decoder.decode_pcm(bytes).unwrap_err();
        assert_eq!(report.parsed.unwrap_err().to_string(), error.to_string());
        assert!(matches!(error,DecodeError::Invalid {field:f,bit:b,..} if f==field && b==bit));
        let node = report.tree.find_by_path(signal).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(
            node.span.end,
            BitPos::new((bit / 8) as u32, (bit % 8) as u8)
        );
        assert!(!report.tree.diagnostics.is_empty());
    }
    for code in [2, 3, 4, 5, 6, 7, 8, 9, 10, 12, 13, 14, 15] {
        let bytes = append(code << 4);
        let report = decoder.inspect(bytes.clone());
        let error = decoder.decode_pcm(bytes).unwrap_err();
        assert_eq!(report.parsed.unwrap_err().to_string(), error.to_string());
        let field = report.tree.find_by_path("extension_type").unwrap();
        assert_eq!(field.status, NodeStatus::Invalid);
        let info = field.value_info().unwrap();
        let reserved = matches!(code, 5..=8 | 15);
        assert_eq!(
            info.status,
            if reserved {
                ValueStatus::Reserved
            } else {
                ValueStatus::Assigned
            }
        );
        assert!(matches!(error,DecodeError::Unsupported{bit:41,tool} if tool==info.label));
    }
}

#[test]
fn ld_wire_boundaries_disallow_short_windows_and_preserve_overlap_on_failure() {
    use crate::raw_data_block::low_delay::{BlockPrefix, FirstElement};
    use wire_codec::WireDecodeWith;
    let asc = AudioSpecificConfig::parse(&[0xb9, 0x89, 0]).unwrap();
    let config = AacCoreConfig::try_from(&asc).unwrap();
    let first = FirstElement::from_config(&asc).unwrap();
    let bytes = Bytes::from_static(&LD_LOW_OVERLAP);
    let shallow = BlockPrefix::inspect_bytes_with(bytes.clone(), first);
    check_tree(&shallow.tree, bytes.len());
    assert!(shallow.tree.find_by_path("common_window").is_none());
    assert_eq!(
        shallow.parsed.unwrap(),
        BlockPrefix::decode_with_exact(bytes.clone(), first).unwrap()
    );
    let mut decoder = Decoder::new(config);
    let initial = decoder.decode_inspected(bytes.clone()).unwrap();
    let tree = initial.tree.unwrap();
    for report in [&tree, &shallow.tree] {
        let tag = report.find_by_path("element_instance_tag").unwrap();
        assert_eq!(tag.value, SyntaxValue::UInt(0));
        assert_eq!(tag.span.start, BitPos::new(0, 0));
        assert_eq!(tag.span.end, BitPos::new(0, 4));
        assert_eq!(report.node_at_bit(BitPos::new(0, 3)), BitHit::Node(tag.id));
        assert!(RawDataBlockUnit::is_contextual(
            report.find_by_path("elements").unwrap()
        ));
    }
    for cut in 0..bytes.len() {
        let mut split = VecDeque::with_capacity(bytes.len());
        split.resize(bytes.len() - cut, 0);
        split.extend(&bytes[..cut]);
        split.drain(..bytes.len() - cut);
        split.extend(&bytes[cut..]);
        let mut reader = ByteReader::new(split);
        let plain = RawDataBlock::decode_wire_with(&mut reader, config).unwrap();
        assert_eq!(reader.remaining(), 0);
        assert_eq!(plain.channels[0].bands[0].bits, 36..41);
        let short = bytes.slice(..cut);
        let error = decoder.decode_pcm(short.clone()).unwrap_err();
        assert!(matches!(
            error,
            DecodeError::Wire(WireCodecError::UnexpectedEof { .. })
        ));
        let report = decoder.inspect(short);
        assert_eq!(report.parsed.unwrap_err().to_string(), error.to_string());
        assert!(
            report
                .tree
                .nodes
                .iter()
                .any(|n| n.status == NodeStatus::Truncated && n.span.end == BitPos::from_byte(cut))
        );
    }
    for (index, mask, path, bit) in [
        (1, 4, "window_sequence", 13),
        (2, 2, "predictor_data_present", 22),
        (4, 0x10, "gain_control_data_present", 35),
    ] {
        let mut bad = bytes.to_vec();
        bad[index] |= mask;
        let report = decoder.inspect(bad.clone().into());
        let error = decoder.decode_pcm(bad.into()).unwrap_err();
        assert_eq!(error.to_string(), report.parsed.unwrap_err().to_string());
        if path == "predictor_data_present" {
            assert!(matches!(error, DecodeError::Unsupported { bit: 22, .. }));
        } else {
            assert!(matches!(error,DecodeError::Invalid {bit:at,..} if at==bit));
        }
        assert_eq!(
            report.tree.find_by_path(path).unwrap().status,
            NodeStatus::Invalid
        );
    }
    // A full extra octet starts at bit 41, before the seven alignment
    // bits. An all-zero EXT_FILL is legal. A data-element extension is
    // not implemented and must not be mistaken for end padding.
    let mut extra = bytes.to_vec();
    extra.push(0);
    let mut probe = Decoder::new(config);
    let extended = probe.decode(extra.clone().into()).unwrap();
    assert_eq!(
        extended.extensions,
        [ExtensionPayload {
            ld_spatial: None,
            extension_type: ExtensionType::Fill,
            bits: 41..49
        }]
    );
    extra[5] |= 0x10;
    assert!(matches!(
        decoder.decode_pcm(extra.into()),
        Err(DecodeError::Unsupported { bit: 41, .. })
    ));
    let next = decoder.decode(bytes).unwrap();
    assert_eq!(
        next.channels[0].overlap,
        initial.channels[0].windowed[512..]
    );
}

fn common_header(b: &mut MsbBitWriter, mask: u64) {
    put(b, 8, 0b0010_0101); // CPE, tag 2, common_window
    put(b, 11, 2); // one long-window band, no prediction
    put(b, 2, 1);
    put(b, 1, mask);
}

fn coded_channel(b: &mut MsbBitWriter, gain: u64, cb: u64) {
    put(b, 8, gain);
    put(b, 4, cb);
    put(b, 5, 1);
    if cb == 13 {
        put(b, 9, 256);
    } else {
        put(b, 1, 0);
    }
    put(b, 3, 0);
    if cb == 1 {
        put(b, 5, 16);
    }
}

fn pair(cb_left: u64, cb_right: u64, mask: u64) -> Bytes {
    let mut b = MsbBitWriter::new();
    common_header(&mut b, mask);
    coded_channel(&mut b, 180, cb_left);
    coded_channel(&mut b, 176, cb_right);
    finish(b)
}

#[test]
fn same_stereo_mask_drives_three_distinct_reconstruction_tools() {
    for (left, right, expected) in [(1, 1, [1.5, 0.5]), (1, 14, [1., 1.]), (1, 15, [1., -1.])] {
        let bytes = pair(left, right, 1);
        let mut decoder = Decoder::new(config(2, false));
        let out = decoder.decode_inspected(bytes.clone()).unwrap();
        assert_eq!(out.first_element, "CPE");
        check_tree(out.tree.as_ref().unwrap(), bytes.len());
        let ms_used = out
            .tree
            .unwrap()
            .find_by_path("ms_mask[0].ms_used")
            .unwrap()
            .clone();
        assert_eq!(ms_used.span.start.to_wire_bits(), 21);
        assert_eq!(ms_used.value, SyntaxValue::Bool(true));
        for (i, ch) in out.channels.iter().enumerate() {
            assert_eq!(ch.tag, Some(2));
            assert!(ch.common_window);
            assert_eq!(ch.header_bits, 0..22);
            assert!(ch.bands[0].ms_used);
            assert_eq!(
                ch.bands[0].stereo,
                match (right, i) {
                    (1, _) => StereoBand::MidSide,
                    (_, 1) => StereoBand::Intensity,
                    _ => StereoBand::Independent,
                }
            );
            assert_eq!(ch.spectrum[0], 2f32.powi(20) * expected[i]);
        }
        assert_eq!(out.channels[0].bits.end, out.channels[1].bits.start);
    }
    let mut decoder = Decoder::new(config(2, false));
    let independent = Decoder::new(config(2, false))
        .decode(pair(13, 13, 0))
        .unwrap();
    assert!(
        independent
            .channels
            .iter()
            .all(|ch| ch.bands[0].stereo == StereoBand::Independent)
    );
    let bytes = pair(13, 13, 1);
    let mut expected = Vec::new();
    for _ in 0..6 {
        let out = decoder.decode(bytes.clone()).unwrap();
        let l = &out.channels[0];
        let r = &out.channels[1];
        for channel in [l, r] {
            assert!(channel.bands[0].noise);
            assert_eq!(channel.bands[0].stereo, StereoBand::CorrelatedNoise);
        }
        assert!((l.bands[0].energy / 2f32.powi(45) - 1.).abs() < 1e-5);
        assert!(
            l.spectrum
                .iter()
                .zip(&r.spectrum)
                .all(|(&x, &y)| x == 2. * y)
        );
        expected.push(out.pcm);
    }
    assert_ne!(expected[1], expected[2]);
    let mut seek = Decoder::new(config(2, false));
    seek.set_frame_index(4);
    seek.decode_pcm(bytes.clone()).unwrap();
    assert_eq!(seek.decode_pcm(bytes).unwrap(), expected[5]);
}

#[test]
fn escape_signs_precede_both_magnitudes_and_pulses_correct_nonzero_lines() {
    let mut b = MsbBitWriter::new();
    put(&mut b, 7, 0);
    put(&mut b, 8, 100);
    put(&mut b, 11, 2);
    put(&mut b, 4, 11);
    put(&mut b, 5, 1);
    put(&mut b, 1, 0);
    put(&mut b, 1, 1);
    put(&mut b, 8, 0); // one pulse, start at SFB 0
    put(&mut b, 5, 0);
    put(&mut b, 4, 1);
    put(&mut b, 2, 0);
    put(&mut b, 5, 4); // book 11, index 288 (16, 16)
    put(&mut b, 2, 2); // minus, plus
    put(&mut b, 5, 0); // escape 16
    put(&mut b, 7, 0b1000001); // escape 33
    put(&mut b, 4, 0); // second pair (0, 0)
    let bytes = finish(b);
    let out = Decoder::new(config(1, false))
        .decode_inspected(bytes.clone())
        .unwrap();
    let ch = &out.channels[0];
    assert_eq!(&ch.quantized[..4], &[-17, 33, 0, 0]);
    assert_eq!(ch.pulses, 1);
    assert_eq!(ch.bands[0].bits.len(), 23);
    let tree = out.tree.unwrap();
    check_tree(&tree, bytes.len());
    assert_eq!(
        tree.find_by_path("escape[1].escape_word")
            .unwrap()
            .span
            .wire_bits(),
        5
    );
    assert_eq!(
        tree.find_by_path("tuple[0].y").unwrap().value,
        SyntaxValue::Int(-16)
    );
}

// Two complete ADTS frames from a generated 750 Hz mono sine. Encoded
// at 48 kHz/32 kb/s with FFmpeg's AAC two-loop encoder, PNS disabled.
// The priming frame was removed before decoding the independent f32le
// reference. The selected packets exercise TNS, grouping and long-stop.
#[test]
fn real_short_blocks_and_long_stop_match_reference_pcm() {
    use crate::adts::AdtsFrame;
    let mut adts = &[
        0xff, 0xf1, 0x4c, 0x40, 0x0d, 0xdf, 0xfc, 0x01, 0x62, 0x95, 0xdc, 0x7b, 0xb2, 0xf4, 0x61,
        0xff, 0xf4, 0x5f, 0xad, 0x3e, 0xbd, 0xe7, 0xfa, 0xff, 0xe9, 0xff, 0xff, 0x74, 0x9d, 0xf1,
        0xbc, 0x14, 0xa5, 0x29, 0x18, 0xc6, 0x21, 0x18, 0xc6, 0x32, 0x94, 0xa5, 0x04, 0x10, 0x40,
        0xa2, 0x8a, 0x29, 0x14, 0x51, 0x44, 0x91, 0x22, 0x44, 0x92, 0x4a, 0x49, 0x49, 0x29, 0x24,
        0x1c, 0x73, 0x88, 0x07, 0x1c, 0xe2, 0x01, 0xc7, 0x38, 0x80, 0x71, 0xce, 0x21, 0xed, 0xbd,
        0xb7, 0xb6, 0xf6, 0xca, 0x52, 0x95, 0x29, 0x4a, 0x4e, 0x97, 0x4b, 0xa5, 0xd3, 0xb0, 0xad,
        0x85, 0x6c, 0x2b, 0x61, 0x4a, 0x28, 0xa2, 0x91, 0x45, 0x14, 0x49, 0x12, 0x24, 0x49, 0x24,
        0xa4, 0x94, 0x92, 0x92, 0x5c, 0xff, 0xf1, 0x4c, 0x40, 0x0e, 0x5f, 0xfc, 0x01, 0x26, 0xf1,
        0x88, 0x90, 0x82, 0x48, 0xb9, 0x4f, 0x55, 0x55, 0xfc, 0x77, 0xfc, 0xfd, 0x6a, 0x4e, 0x9c,
        0x2e, 0xed, 0x35, 0x77, 0x2b, 0xa9, 0xaf, 0xb7, 0xdf, 0xf6, 0xfd, 0x5a, 0x48, 0x0a, 0x36,
        0xc2, 0x00, 0x9d, 0xf7, 0x3e, 0x41, 0x34, 0xd3, 0x4d, 0x34, 0xae, 0x44, 0x77, 0x08, 0x55,
        0x53, 0x9a, 0x69, 0xa1, 0x09, 0xd9, 0xfd, 0xfd, 0xc3, 0xff, 0x1f, 0x01, 0xdf, 0x7f, 0x72,
        0x1f, 0x1f, 0x00, 0x7b, 0xfb, 0x90, 0xf8, 0xfe, 0x24, 0xb7, 0x0f, 0xe2, 0x65, 0xf1, 0x41,
        0xe4, 0xfe, 0x26, 0x4f, 0x31, 0x8b, 0xf8, 0x99, 0x7c, 0x40, 0x52, 0xf0, 0x79, 0x3f, 0x8c,
        0x59, 0x7f, 0x84, 0x18, 0xbf, 0x88, 0x00, 0x01, 0x2c, 0xc0, 0x00, 0x4b, 0x30, 0x0e,
    ][..];
    let mut decoder = Decoder::new(config(1, false));
    let mut filters = 0;
    for (sequence, power, samples) in [
        (
            WindowSequence::EightShort,
            11.713918669,
            [
                0.,
                -0.0846425,
                0.19792855,
                -0.2039204,
                0.12524267,
                -0.053642433,
            ],
        ),
        (
            WindowSequence::LongStop,
            8.191862012,
            [
                0.12072505,
                -0.059056297,
                0.110978074,
                -0.12823656,
                0.08506337,
                -0.05667042,
            ],
        ),
    ] {
        let header = AdtsFrame::parse(adts).unwrap().header;
        let payload = &adts[header.payload_offset()..header.aac_frame_length];
        let result = decoder
            .decode_inspected(Bytes::copy_from_slice(payload))
            .unwrap();
        let channel = &result.channels[0];
        assert_eq!(channel.window_sequence, sequence);
        assert_eq!(
            channel.window_groups.iter().sum::<u8>(),
            if sequence == WindowSequence::EightShort {
                8
            } else {
                1
            }
        );
        filters += channel.tns_filters.len();
        for filter in &channel.tns_filters {
            assert!(!filter.bits.is_empty());
            assert!(filter.lines.end <= channel.spectrum.len());
        }
        check_tree(&result.tree.unwrap(), payload.len());
        for (i, sample) in [143, 507, 588, 690, 921, 1019].into_iter().zip(samples) {
            assert!(
                (result.pcm[i] - sample).abs() < 5e-7,
                "{sequence:?}, sample {i}"
            );
        }
        let sum: f64 = result.pcm.iter().map(|&v| f64::from(v).powi(2)).sum();
        assert!((sum - power).abs() < 0.00001);
        adts = &adts[header.aac_frame_length..];
    }
    assert!(adts.is_empty());
    assert_eq!(filters, 2);
}

fn eight_short_windows() -> Bytes {
    let mut b = MsbBitWriter::new();
    put(&mut b, 7, 0);
    put(&mut b, 8, 180);
    put(&mut b, 4, 0b0100);
    put(&mut b, 4, 1);
    put(&mut b, 7, 0x7f);
    put(&mut b, 4, 1);
    put(&mut b, 3, 1);
    put(&mut b, 4, 0);
    for i in 0..8 {
        put(&mut b, 5, 16 + (i % 2));
    }
    finish(b)
}

#[test]
fn transition_windows_cite_only_the_parts_of_the_previous_block_that_reach_the_sum() {
    use WindowSequence::{EightShort, LongStart, LongStop, OnlyLong};

    for small in [false, true] {
        let mut decoder = Decoder::tracking_windows(config(1, small));
        let n = decoder.samples_per_frame();
        let mut start = SINGLE.to_vec();
        start[2] |= 0x40; // LONG_START_SEQUENCE
        let mut stop = SINGLE.to_vec();
        stop[2] |= 0xc0; // LONG_STOP_SEQUENCE
        let single = Bytes::from_static(SINGLE);
        let first = decoder.decode(single.clone()).unwrap();
        let mut prior = WindowInput {
            inputs_back: 1,
            bits: first.channels[0].bits.clone(),
        };
        let shape = WindowInput {
            inputs_back: 1,
            bits: 18..19,
        };
        for (sequence, bytes) in [
            (LongStart, Bytes::from(start)),
            (EightShort, eight_short_windows()),
            (LongStop, Bytes::from(stop)),
            (OnlyLong, single),
        ] {
            let frame = decoder.decode(bytes).unwrap();
            let channel = &frame.channels[0];
            assert_eq!(channel.window_sequence, sequence);
            match channel.windows.as_slice() {
                [all] if matches!(sequence, LongStart | OnlyLong) => {
                    assert_eq!(all.samples, 0..n);
                    assert!(all.current.contains(&shape));
                    assert!(all.previous.contains(&prior));
                }
                [lead, ramp, rest] if matches!(sequence, EightShort | LongStop) => {
                    assert_eq!(lead.samples, 0..7 * n / 16);
                    assert_eq!(ramp.samples, 7 * n / 16..9 * n / 16);
                    assert_eq!(rest.samples, 9 * n / 16..n);
                    assert_eq!(
                        lead.current,
                        [WindowInput {
                            inputs_back: 0,
                            bits: 16..18
                        }]
                    );
                    assert!(ramp.current.contains(&shape));
                    assert!(!rest.current.contains(&shape));
                    assert_eq!(lead.previous, ramp.previous);
                    assert!(ramp.previous.contains(&prior));
                    assert!(rest.previous.is_empty());
                }
                spans => panic!("unexpected {sequence:?} support: {spans:?}"),
            }
            prior.bits = channel.bits.clone();
        }
    }
}

#[test]
fn every_short_transform_matches_a_cosine_in_its_own_time_interval() {
    for small in [false, true] {
        let mut decoder = Decoder::tracking_windows(config(1, small));
        let bytes = eight_short_windows();
        let out = decoder.decode(bytes.clone()).unwrap();
        let n = decoder.samples_per_frame() / 8;
        let ch = &out.channels[0];
        assert_eq!(ch.window_groups, [8]);
        assert_eq!(ch.bands.len(), 8);
        let pad = (7 * n) / 2;
        assert!(ch.windowed[..pad].iter().all(|v| *v == 0.));
        assert!(ch.windows.iter().all(|w| w.previous.is_empty()));
        let next = decoder.decode(bytes).unwrap();
        let [lead, ramp, rest] = next.channels[0].windows.as_slice() else {
            panic!("expected switched head, ramp and current-only samples");
        };
        assert_eq!(lead.samples, 0..pad);
        assert_eq!(
            lead.current,
            [WindowInput {
                inputs_back: 0,
                bits: 16..18
            }]
        );
        assert_eq!(ramp.samples, pad..pad + n);
        assert_eq!(rest.samples, pad + n..8 * n);
        let selector = WindowInput {
            inputs_back: 1,
            bits: 18..19,
        };
        assert!(ramp.current.contains(&selector));
        assert!(!rest.current.contains(&selector));
        assert_eq!(lead.previous, ramp.previous);
        assert!(ramp.previous.contains(&WindowInput {
            inputs_back: 1,
            bits: ch.bits.clone()
        }));
        assert!(rest.previous.is_empty());
        for i in 0..8 {
            assert_eq!(ch.bands[i].window as usize, i);
            assert_eq!(ch.bands[i].lines, i * n..i * n + 4);
            let amplitude = if i % 2 == 0 { 32. } else { -32. };
            for j in 0..(2 * n) {
                let angle = (j as f64 + 0.5) * PI / (2 * n) as f64;
                let expected = (angle + PI * 0.25).cos() * amplitude / n as f64;
                assert!((f64::from(ch.imdct[2 * n * i + j]) - expected).abs() < 2e-8);
            }
        }
    }
}

#[test]
fn an_excerpt_can_select_the_missing_left_window_without_altering_subsequent_blocks() {
    let mut block = SINGLE.to_vec();
    block[2] |= 0x20;
    let bytes = Bytes::from(block);
    let mut standard = Decoder::new(config(1, false));
    let mut capture = Decoder::new(config(1, false)).with_initial_sine_window();
    let first = standard.decode_pcm(bytes.clone()).unwrap();
    let other = capture.decode_pcm(bytes.clone()).unwrap();
    assert_ne!(first, other);
    assert_eq!(
        standard.decode_pcm(bytes.clone()).unwrap(),
        capture.decode_pcm(bytes.clone()).unwrap()
    );
    capture.reset();
    assert_eq!(capture.decode_pcm(bytes).unwrap(), other);
}

// One ELD single-channel element. The first octet is the global gain,
// then max_sfb, codebook 1, one band, scale delta 0, no TNS and tuple 67.
const ELD_LINE: &[u8] = &[0xb4, 0x04, 0x42, 0x40];
const ELD_SILENCE: &[u8] = &[0x64, 0x00];

#[test]
fn eld_asymmetric_filter_carries_three_periods_only_on_success() {
    use crate::raw_data_block::low_delay::{BlockPrefix, FirstElement, Header, Single};
    use wire_codec::WireDecodeWith;
    let line = Bytes::from_static(ELD_LINE);
    let silence = Bytes::from_static(ELD_SILENCE);
    for (third, n) in [(0x20, 512usize), (0x30, 480)] {
        let asc = AudioSpecificConfig::parse(&[0xf8, 0xe6, third, 0]).unwrap();
        let config = AacCoreConfig::try_from(&asc).unwrap();
        assert_eq!(config.samples_per_frame(), n);
        assert_eq!(config.core_preroll(), 3);
        let first = FirstElement::from_config(&asc).unwrap();
        assert_eq!(first, FirstElement::EldSingle);
        let shallow = BlockPrefix::inspect_bytes_with(line.clone(), first);
        check_tree(&shallow.tree, line.len());
        let plain = BlockPrefix::decode_with_exact(line.clone(), first).unwrap();
        assert_eq!(shallow.parsed.unwrap(), plain);
        assert_eq!(plain.header, Header::EldSingle(Single { global_gain: 180 }));
        let mut decoder = Decoder::tracking_windows(config);
        let frame = decoder.decode_inspected(line.clone()).unwrap();
        assert_eq!(frame.profile, OutputProfile::Eld);
        let tree = frame.tree.unwrap();
        check_tree(&tree, line.len());
        for report in [&shallow.tree, &tree] {
            for field in [
                "id_syn_ele",
                "element_instance_tag",
                "common_window",
                "window_sequence",
                "window_shape",
            ] {
                assert!(report.find_by_path(field).is_none(), "{field}");
            }
            let gain = report.find_by_path("global_gain").unwrap();
            assert_eq!(gain.value, SyntaxValue::UInt(180));
            assert_eq!(gain.span.start, BitPos::new(0, 0));
            assert_eq!(gain.span.end, BitPos::new(1, 0));
            assert_eq!(report.node_at_bit(BitPos::new(0, 7)), BitHit::Node(gain.id));
        }
        let ch = &frame.channels[0];
        assert_eq!(ch.tag, None);
        assert_eq!(ch.header_bits, 0..0);
        assert_eq!(ch.bits, 0..30);
        assert_eq!(ch.window_bits, None);
        assert_eq!(
            ch.windows[0].current,
            [WindowInput {
                inputs_back: 0,
                bits: 0..30
            }]
        );
        assert!(ch.windows[0].previous.is_empty());
        assert_eq!(ch.bands[0].bits, 25..30);
        assert_eq!(&ch.quantized[..4], &[1, 0, 0, 0]);
        assert_eq!(ch.imdct.len(), 15 * n / 4);
        assert_eq!(ch.windowed.len(), 15 * n / 4);
        for (i, &sample) in ch.imdct.iter().enumerate() {
            let phase = (i as f64 + 0.5 - n as f64 / 4.) * PI / (2 * n) as f64;
            let expected = -phase.cos() * 32. / n as f64;
            assert!((sample as f64 - expected).abs() < 1e-8, "{n} {i}");
        }
        assert_eq!(frame.pcm, ch.windowed[..n]);
        for cut in 0..line.len() {
            let partial = line.slice(..cut);
            let error = decoder.decode_pcm(partial.clone()).unwrap_err();
            assert!(matches!(
                error,
                DecodeError::Wire(WireCodecError::UnexpectedEof { .. })
            ));
            let report = decoder.inspect(partial);
            assert_eq!(report.parsed.unwrap_err().to_string(), error.to_string());
            assert!(!report.tree.diagnostics.is_empty());
        }
        for period in 1..=3 {
            let frame = decoder.decode(silence.clone()).unwrap();
            let mut expected = ch.windowed[period * n..]
                .iter()
                .copied()
                .take(n)
                .collect::<Vec<_>>();
            assert!(expected.iter().any(|x| x.abs() > 1e-6));
            expected.resize(n, 0.);
            assert_eq!(frame.channels[0].overlap, expected);
            assert_eq!(frame.pcm, expected);
            let spans = &frame.channels[0].windows;
            let first = &spans[0];
            assert_eq!(first.previous.len(), period);
            assert_eq!(
                first.previous[period - 1],
                WindowInput {
                    inputs_back: period,
                    bits: 0..30
                }
            );
            if period == 3 {
                assert_eq!(spans.len(), 2);
                assert_eq!(first.samples, 0..3 * n / 4);
                assert_eq!(spans[1].samples, 3 * n / 4..n);
                assert_eq!(spans[1].previous, first.previous[..2]);
            } else {
                assert_eq!(first.samples, 0..n);
            }
        }
        assert_eq!(decoder.decode_pcm(silence.clone()).unwrap(), vec![0.; n]);
        assert_eq!(decoder.decode_pcm(line.clone()).unwrap(), frame.pcm);
        decoder.reset();
        assert_eq!(decoder.decode_pcm(silence.clone()).unwrap(), vec![0.; n]);
    }
}

#[test]
fn eld_pair_header_and_extension_limits_agree_across_entry_points() {
    use crate::raw_data_block::{
        MsMask,
        low_delay::{BlockPrefix, FirstElement, Header, Pair},
    };
    use wire_codec::WireDecodeWith;
    let asc = AudioSpecificConfig::parse(&[0xf8, 0xe6, 0x40, 0]).unwrap();
    let config = AacCoreConfig::try_from(&asc).unwrap();
    let first = FirstElement::from_config(&asc).unwrap();
    assert_eq!(first, FirstElement::EldPair);
    // max_sfb=0, all MS, two silent channels, no common_window bit.
    let data = Bytes::from_static(&[0x02, 0x64, 0x32, 0]);
    let prefix = BlockPrefix::inspect_bytes_with(data.clone(), first);
    let plain = BlockPrefix::decode_with_exact(data.clone(), first).unwrap();
    assert_eq!(prefix.parsed.unwrap(), plain);
    assert_eq!(
        plain.header,
        Header::EldPair(Pair {
            max_sfb: 0,
            ms_mask_present: MsMask::All
        })
    );
    let mut decoder = Decoder::new(config);
    let decoded = decoder.decode_inspected(data.clone()).unwrap();
    assert_eq!(decoded.pcm, vec![0.; 1024]);
    for ch in &decoded.channels {
        assert_eq!(ch.header_bits, 0..8);
        assert_eq!(ch.tag, None);
        assert_eq!(ch.ms_mask_present, MsMask::All);
    }
    let tree = decoded.tree.unwrap();
    for report in [&prefix.tree, &tree] {
        check_tree(report, data.len());
        let mask = report.find_by_path("ms_mask_present").unwrap();
        assert_eq!(mask.meaning.as_deref(), Some("All"));
        assert_eq!(mask.value_info().unwrap().label, "All");
        assert_eq!(mask.span.start, BitPos::new(0, 6));
        assert_eq!(mask.span.end, BitPos::new(1, 0));
        assert_eq!(report.node_at_bit(BitPos::new(0, 6)), BitHit::Node(mask.id));
        assert!(report.find_by_path("common_window").is_none());
        assert!(report.find_by_path("element_instance_tag").is_none());
    }
    let bad = Bytes::from_static(&[0x03, 0x64, 0x32, 0]);
    let prefix = BlockPrefix::inspect_bytes_with(bad.clone(), first);
    assert_eq!(
        prefix.parsed.unwrap_err().to_string(),
        BlockPrefix::decode_with_exact(bad.clone(), first)
            .unwrap_err()
            .to_string()
    );
    let report = decoder.inspect(bad.clone());
    assert!(matches!(
        decoder.decode_pcm(bad),
        Err(DecodeError::Invalid { bit: 6, .. })
    ));
    assert!(matches!(
        report.parsed,
        Err(DecodeError::Invalid { bit: 6, .. })
    ));
    for tree in [&prefix.tree, &report.tree] {
        let mask = tree.find_by_path("ms_mask_present").unwrap();
        assert_eq!(mask.status, NodeStatus::Invalid);
        assert_eq!(mask.span.start, BitPos::new(0, 6));
    }
    let extended = AudioSpecificConfig::parse(&[
        0xf8, 0xec, 0x21, 0xbd, 0x80, 0x9e, 0x48, 0x6f, 0x2e, 0x10, 0x00, 0x00,
    ])
    .unwrap();
    assert_eq!(
        FirstElement::from_config(&extended),
        Some(FirstElement::EldSingle)
    );
    let config = AacCoreConfig::try_from(&extended).unwrap();
    assert_eq!((config.channels(), config.output_channels()), (1, 2));
    assert_eq!(
        (config.sample_rate(), config.output_sample_rate()),
        (24_000, 48_000)
    );
    assert_eq!(config.ld_mps_slots(), Some(16));
    assert_eq!(config.ld_synthesis_delay(), Some(64));
    // The syntax reader can inspect arbitrary downmix gain, but this
    // signal cannot be rendered by the fixed-gain matrix.
    let mut bytes = extended.to_bytes().unwrap().to_vec();
    bytes[9] |= 0x40;
    let unsupported = AudioSpecificConfig::parse(&bytes).unwrap();
    assert!(RawInspector::try_new(&unsupported).is_ok());
    assert_eq!(
        AacCoreConfig::try_from(&unsupported),
        Err(AacCoreConfigError::LowDelaySurround)
    );
}
