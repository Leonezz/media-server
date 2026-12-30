//! Independent ELD access units. FDK-AAC 2.0.3 vectors use no bitrate
//! padding here. The trailing ER fill was removed at the payload boundary.
use super::*;

const MONO: &[u8] = &[0xf8, 0xe6, 0x31, 0x28, 0x80, 0xbc, 0];
const FIXED: &[u8] = &[0xa0, 0x14, 0x0a, 0x06, 0, 0, 7, 0];

fn decoder(bytes: &[u8]) -> Decoder {
    let asc = AudioSpecificConfig::parse(bytes).unwrap();
    Decoder::try_new(&asc).unwrap()
}

#[test]
fn low_delay_core_clocks_do_not_bypass_the_sbr_grid() {
    use crate::{
        mpeg4_configuration::audio_specific_config::sampling_frequency_index::{
            KnownFrequencyIndex, SamplingFrequency,
        },
        raw_data_block::AacCoreConfigError,
    };
    for (bytes, multiplier) in [(MONO, 1), (&[0xf8, 0xec, 0x31, 0xa7, 0, 0][..], 2)] {
        let mut asc = AudioSpecificConfig::parse(bytes).unwrap();
        for hz in [7_350, 64_000, 88_200, 96_000] {
            asc.sampling_frequency =
                SamplingFrequency::Indexed(KnownFrequencyIndex::from_hz(hz).unwrap());
            assert_eq!(
                AacCoreConfig::try_from(&asc),
                Err(AacCoreConfigError::LowDelaySbr)
            );
            assert!(matches!(
                RawInspector::try_new(&asc),
                Err(AacCoreConfigError::LowDelaySbr)
            ));
        }
        for hz in [8_000, 11_025, 12_000, 16_000] {
            asc.sampling_frequency =
                SamplingFrequency::Indexed(KnownFrequencyIndex::from_hz(hz).unwrap());
            let parsed = AudioSpecificConfig::parse(&asc.to_bytes().unwrap()).unwrap();
            let core = AacCoreConfig::try_from(&parsed).unwrap();
            assert_eq!(
                (core.sample_rate(), core.output_sample_rate()),
                (hz, hz * multiplier)
            );
            assert_eq!(
                Decoder::try_new(&parsed).unwrap().sample_rate(),
                hz * multiplier
            );
            RawInspector::try_new(&parsed).unwrap();
        }
    }
}

#[test]
fn fixed_grids_use_the_asc_without_a_fill_header_or_a_doubled_transform() {
    for (asc, raw, output, kx, end) in [
        (MONO, FIXED, 480, 9, 60),
        (
            &[0xf8, 0xec, 0x31, 0xa7, 0, 0],
            &[0xa0, 0x14, 0x0a, 0x04, 0, 0, 1, 0xc0],
            960,
            11,
            64,
        ),
    ] {
        let config = AudioSpecificConfig::parse(asc).unwrap();
        assert_eq!(
            AacCoreConfig::try_from(&config)
                .unwrap()
                .ld_synthesis_delay(),
            Some(if output == 480 { 32 } else { 64 })
        );
        assert_eq!(config.output_samples_per_frame(), Some(output as u32));
        let mut plain = decoder(asc);
        let mut traced = decoder(asc);
        assert_eq!(plain.config().samples_per_frame(), 480);
        assert_eq!(plain.samples_per_frame(), output);
        assert_eq!(plain.sample_rate(), 48_000);
        let bytes = Bytes::from_static(raw);
        for len in 0..bytes.len() {
            let err = plain.decode_pcm(bytes.slice(..len)).unwrap_err();
            let report = traced.inspect(bytes.slice(..len));
            assert_eq!(report.parsed.unwrap_err().to_string(), err.to_string());
            assert!(!report.tree.diagnostics.is_empty());
        }
        for i in 0..=raw.len() {
            let mut queue = VecDeque::with_capacity(raw.len());
            queue.resize(raw.len() - i, 0u8);
            queue.extend(&raw[..i]);
            queue.drain(..raw.len() - i);
            queue.extend(&raw[i..]);
            let mut cursor = ByteReader::new(queue);
            let block = RawDataBlock::decode_wire_with(&mut cursor, plain.config()).unwrap();
            assert_eq!(block.sbr.len(), 1);
            assert_eq!(cursor.remaining(), 0);
        }
        let pcm = plain.decode_pcm(bytes.clone()).unwrap();
        let frame = traced.decode_inspected(bytes).unwrap();
        assert_eq!(frame.profile, OutputProfile::EldSbr);
        assert_eq!(frame.pcm.len(), output);
        assert_eq!(frame.pcm, pcm);
        assert!(frame.pending_sbr.is_empty());
        let ext = &frame.sbr[0];
        assert_eq!(ext.bits, 24..end);
        assert_eq!(ext.header, SbrHeaderSource::Configuration);
        assert_eq!(ext.kx, kx);
        assert_eq!(ext.envelopes[0].slots, 0..15);
        let grid = ext.low_delay_grid.unwrap();
        assert_eq!(grid.transient_position(), None);
        assert_eq!(grid.amplitude_override(), Some(true));
        let tree = frame.tree.unwrap();
        check_tree(&tree, raw.len());
        let node = tree
            .find_by_path("ld_sbr_data[0].sbr_grid[0].bs_amp_res")
            .unwrap();
        assert_eq!(
            (node.span.start, node.span.end),
            (BitPos::new(3, 5), BitPos::new(3, 6))
        );
        assert_eq!(tree.node_at_bit(BitPos::new(3, 5)), BitHit::Node(node.id));
        assert!(tree.find_by_path("extension_type").is_none());
    }
}

#[test]
fn explicit_ld_amplitude_changes_reuse_the_transmitted_index() {
    // With FIXFIX-1 ELD signals the step, unlike the GA override. FDK
    // AAC 2.0.3 gives identical PCM for these time deltas and absolute
    // index 16 on both sides of each change. Rescaling to 32 differs.
    let mut delta = decoder(MONO);
    let mut absolute = decoder(MONO);
    let coarse = Bytes::from_static(&[0xa0, 0x14, 0x0a, 0x06, 0x02, 0, 0x01, 0xb5, 0x98]);
    let fine = Bytes::from_static(&[0xa0, 0x14, 0x0a, 0x02, 0x01, 0, 0, 0, 0x6d, 0x66]);
    let time_fine = Bytes::from_static(&[0xa0, 0x14, 0x0a, 0x03, 0, 0, 0, 0x0d, 0xac, 0xc0]);
    let time_coarse = Bytes::from_static(&[0xa0, 0x14, 0x0a, 0x07, 0, 0, 0x36, 0xb3, 0]);
    for (packet, reference) in [
        (coarse.clone(), coarse.clone()),
        (time_fine, fine),
        (time_coarse, coarse),
    ] {
        let decoded = delta.decode_inspected(packet).unwrap();
        assert_eq!(decoded.pcm, absolute.decode_pcm(reference).unwrap());
        assert!(decoded.tree.unwrap().diagnostics.is_empty());
    }
}

#[test]
fn aacf_in_band_header_then_coupled_grid_reuse_the_same_physical_bits() {
    let asc = AudioSpecificConfig::parse(&[0xf8, 0xe6, 0x41, 0x34, 0xe0, 0]).unwrap();
    let mut stream = Decoder::try_new(&asc).unwrap();
    let first: &[u8] = &[
        0, 0x68, 0x34, 0x3a, 0x70, 0x08, 0xc0, 0, 0, 0x38, 0x60, 1, 0x80,
    ];
    let second: &[u8] = &[0, 0x68, 0x34, 8, 0xc0, 0, 0, 0x34, 0x60, 1, 0x80];
    let mut reader = RawInspector::try_new(&asc)
        .unwrap()
        .with_sbr_startup(SbrStartup::RequireInBand);
    let dependent = Bytes::from_static(second);
    assert!(reader.inspect(Bytes::from_static(first)).parsed.is_ok());
    assert!(matches!(
        reader.inspect(dependent.clone()).parsed,
        Err(DecodeError::MissingHeader { .. })
    ));
    reader.advance(Bytes::from_static(first)).unwrap();
    assert!(
        reader
            .advance(dependent.slice(..dependent.len() - 1))
            .is_err()
    );
    assert!(reader.inspect(dependent.clone()).parsed.is_ok());
    reader.reset();
    assert!(matches!(
        reader.inspect(dependent).parsed,
        Err(DecodeError::MissingHeader { .. })
    ));
    for (bytes, header, end) in [
        (first, SbrHeaderSource::InBand, 102),
        (second, SbrHeaderSource::PreviousFrame, 86),
    ] {
        let frame = stream.decode_inspected(Bytes::from_static(bytes)).unwrap();
        assert_eq!(frame.pcm.len(), 1024);
        assert_eq!(frame.sbr.len(), 2);
        for ext in &frame.sbr {
            assert_eq!(ext.bits, 26..end);
            assert_eq!(ext.header, header);
            assert_eq!(ext.envelopes[0].slots, 0..16);
            assert!(ext.coupled);
        }
        let tree = frame.tree.unwrap();
        check_tree(&tree, bytes.len());
        let flag = tree.find_by_path("ld_sbr_data[0].bs_header_flag").unwrap();
        assert_eq!(flag.span.start, BitPos::new(3, 2));
        assert_eq!(tree.node_at_bit(flag.span.start), BitHit::Node(flag.id));
        assert!(tree.find_by_path("ld_sbr_data[1]").is_none());
    }
}

#[test]
fn surround_layout_reads_the_three_full_range_elements_once_and_skips_lfe() {
    let mut dec = decoder(&[0xf8, 0xec, 0xc1, 0xad, 0, 0x2d, 0, 0xaf, 0x68, 5, 0x70, 0]);
    let raw = &[
        0xa0, 0x14, 0x0a, 0x14, 0xa0, 0x02, 0xa8, 0x00, 0xa1, 0x4a, 0x00, 0x2a, 0x80, 0x0a, 0xa0,
        0x0c, 0x06, 0x06, 0x00, 0x00, 0x00, 0x1c, 0x04, 0x40, 0x00, 0x00, 0x03, 0x80, 0xc0, 0x18,
        0x01, 0x10, 0x00, 0x00, 0x00, 0xe0, 0x30, 0x06, 0x00,
    ];
    let frame = dec.decode_inspected(Bytes::from_static(raw)).unwrap();
    assert_eq!(frame.pcm.len(), 6 * 1024);
    assert_eq!(
        frame
            .sbr
            .iter()
            .map(|s| (s.channel, s.bits.clone()))
            .collect::<Vec<_>>(),
        [
            (0, 179..245),
            (1, 179..245),
            (2, 136..179),
            (4, 245..311),
            (5, 245..311)
        ]
    );
    let tree = frame.tree.unwrap();
    check_tree(&tree, raw.len());
    for (element, start) in [136, 179, 245].into_iter().enumerate() {
        let flag = tree
            .find_by_path(&format!("ld_sbr_data[{element}].bs_header_flag"))
            .unwrap();
        let pos = BitPos::new(start / 8, (start % 8) as u8);
        assert_eq!(flag.span.start, pos);
        assert_eq!(tree.node_at_bit(pos), BitHit::Node(flag.id));
    }
}

#[test]
fn crc_excludes_the_eld_tail_and_failure_keeps_the_previous_predictors() {
    // CRC-10 = 0x0ba over bits [34,70). No FIL extension type or alignment.
    const PROTECTED: &[u8] = &[0xf8, 0xe6, 0x31, 0x68, 0x80, 0xbc, 0];
    let mut protected = decoder(PROTECTED);
    let bytes = Bytes::from_static(&[0xa0, 0x14, 0x0a, 0x2e, 0x81, 0x80, 0, 1, 0xc0]);
    let mut reference = decoder(MONO);
    for index in 0..2 {
        let frame = protected.decode_inspected(bytes.clone()).unwrap();
        assert_eq!(
            frame.pcm,
            reference.decode_pcm(Bytes::from_static(FIXED)).unwrap()
        );
        assert_eq!(frame.sbr[0].bits, 24..70);
        let tree = frame.tree.unwrap();
        check_tree(&tree, bytes.len());
        let mut corrupt = bytes.to_vec();
        corrupt[3] ^= 0x80;
        let data = Bytes::from(corrupt);
        let plain = protected.decode_pcm(data.clone()).unwrap_err();
        assert!(matches!(plain, DecodeError::Checksum { bit: 24, .. }));
        let report = protected.inspect(data);
        assert_eq!(report.parsed.unwrap_err().to_string(), plain.to_string());
        let node = report.tree.find_by_path("bs_sbr_crc_bits").unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(
            (node.span.start, node.span.end),
            (BitPos::new(3, 0), BitPos::new(4, 2))
        );
        assert_eq!(report.tree.diagnostics[0].span, node.span);
        assert_eq!(protected.frame_index, index + 1);
    }
    let mut seek = decoder(PROTECTED);
    let mut corrupt = bytes.to_vec();
    corrupt[3] ^= 0x80;
    let distant = Decoder::SBR_WARMUP + 1;
    seek.preroll(bytes.clone(), distant + 1).unwrap();
    assert!(matches!(
        seek.preroll(corrupt.into(), distant),
        Err(DecodeError::Checksum { bit: 24, .. })
    ));
    assert_eq!(seek.frame_index, 1);
    assert!(seek.history.is_empty());
    assert_eq!(seek.sbr.len(), 1);
    for distance in (1..=distant).rev() {
        seek.preroll(bytes.clone(), distance).unwrap();
        assert_eq!(seek.history.is_empty(), distance > Decoder::SBR_WARMUP);
        if distance <= Decoder::SBR_WARMUP {
            protected.decode_pcm(bytes.clone()).unwrap();
        }
    }
    assert_eq!(seek.frame_index, protected.frame_index);
    assert_eq!(
        seek.decode_pcm(bytes.clone()).unwrap(),
        protected.decode_pcm(bytes).unwrap()
    );
}

#[test]
fn eld_extended_data_cannot_outlive_the_physical_block() {
    for (suffix, complete_size) in [(&[0x11][..], true), (&[0x1f], false), (&[0x1f, 0], true)] {
        // bs_extended_data at bit 59. There is no enclosing FIL length.
        let mut raw = FIXED[..7].to_vec();
        raw.extend_from_slice(suffix);
        let mut stream = decoder(MONO);
        let bytes = Bytes::from(raw);
        let plain = stream.decode_pcm(bytes.clone()).unwrap_err();
        let report = stream.inspect(bytes);
        assert_eq!(plain.to_string(), report.parsed.unwrap_err().to_string());
        let field = if complete_size {
            assert!(matches!(
                plain,
                DecodeError::Invalid {
                    field: "bs_extension_size",
                    bit: 60,
                    ..
                }
            ));
            "bs_extension_size"
        } else {
            "bs_esc_count"
        };
        let node = report.tree.find_by_path(field).unwrap();
        assert_eq!(
            node.status,
            if complete_size {
                NodeStatus::Invalid
            } else {
                NodeStatus::Truncated
            }
        );
        assert!(report.tree.find_by_path("bs_extension_id").is_none());
        assert!(!report.tree.diagnostics.is_empty());
    }
}

#[test]
fn a_480_sample_frame_cannot_signal_a_sixteenth_transient_slot() {
    let mut stream = decoder(MONO);
    for (code, field, bit) in [
        (0x3e, "bs_transient_position", 27),
        (0x18, "bs_num_env", 27),
    ] {
        let bytes = Bytes::from(vec![0xa0, 0x14, 0x0a, code]);
        let plain = stream.decode_pcm(bytes.clone()).unwrap_err();
        assert!(matches!(&plain,DecodeError::Invalid {field:f, bit:b, ..} if *f==field && *b==bit));
        let report = stream.inspect(bytes);
        assert_eq!(report.parsed.unwrap_err().to_string(), plain.to_string());
        let node = report.tree.find_by_path(field).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.span.start, BitPos::new(3, 3));
        assert_eq!(report.tree.diagnostics[0].span, node.span);
        assert_eq!(stream.frame_index, 0);
    }
}

#[test]
fn a_mutated_header_cannot_bypass_the_shared_grid_validation() {
    use crate::{
        mpeg4_configuration::audio_specific_config::SpecificConfig,
        raw_data_block::AacCoreConfigError,
    };
    let mut asc = AudioSpecificConfig::parse(MONO).unwrap();
    let SpecificConfig::ELD(eld) = &mut asc.specific_config else {
        panic!()
    };
    let header = &mut eld.ld_sbr.as_mut().unwrap().ld_sbr_header[0];
    header.bs_start_freq = u8::MAX;
    assert!(header.frequency_bands(48_000).is_none());
    assert_eq!(
        AacCoreConfig::try_from(&asc),
        Err(AacCoreConfigError::LowDelaySbr)
    );
    assert!(asc.to_bytes().is_err());
}
