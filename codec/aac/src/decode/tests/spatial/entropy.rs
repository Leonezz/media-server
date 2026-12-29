//! FDK-AAC and independently packed low-delay MPEG Surround parameter vectors.
use super::*;
use crate::decode::spatial::{
    DataMode, Direction, Encoding, PairSymbol, Scheme, SmoothMode, SpatialFrame, Stride,
};

fn parse(config: &[u8], tail: &[u8]) -> SpatialFrame {
    let asc = AudioSpecificConfig::parse(config).unwrap();
    let mut reader = RawInspector::try_new(&asc).unwrap();
    let data = packet(tail);
    let report = reader.inspect(data.clone());
    let block = report.parsed.unwrap();
    check_tree(&report.tree, data.len());
    reader.advance(data).unwrap();
    let mut it = block.extensions.into_iter();
    let extension = it.next().unwrap();
    assert!(it.next().is_none());
    assert_eq!(extension.bits, 79..79 + tail.len() * 8);
    extension.ld_spatial.unwrap().spatial_frame.unwrap()
}

#[test]
fn fdk_ott_ends_before_the_next_fill_extension() {
    // FDK-AAC 2.0.3 MODE_212, 48 kHz, 512, dual-rate, 64 kb/s.
    // Shorten the trailing fill only. There are fifteen parameter bands.
    let asc = AudioSpecificConfig::parse(&[
        0xf8, 0xec, 0x21, 0xbb, 0x60, 0x9c, 0x48, 0x6f, 0x4e, 0x10, 0, 0,
    ])
    .unwrap();
    let reader = RawInspector::try_new(&asc).unwrap();
    let bytes = Bytes::from_static(&[
        0xa0, 0x14, 0x0a, 0x06, 0, 0, 0, 0x70, 0x93, 0x38, 0x08, 0, 0x06, 0x0b, 0xc0, 0, 0x10,
        0xa5, 0xa5,
    ]);
    let report = reader.inspect(bytes.clone());
    let block = report.parsed.unwrap();
    check_tree(&report.tree, bytes.len());
    let [spatial, fill] = block.extensions.as_slice() else {
        panic!()
    };
    assert_eq!(spatial.bits, 64..128);
    assert_eq!(fill.bits, 128..152);
    assert_eq!(fill.extension_type, ExtensionType::FillData);
    let frame = spatial
        .ld_spatial
        .as_ref()
        .unwrap()
        .spatial_frame
        .as_ref()
        .unwrap();
    assert_eq!(frame.ott_cld.bs_data_mode, [DataMode::New]);
    let Encoding::Huffman(cld) = &frame.ott_cld.groups[0].encoding else {
        panic!()
    };
    assert_eq!(cld.coding_scheme, Scheme::OneDimensional);
    let vector = &cld.vectors[0];
    assert_eq!(vector.diff_type, Direction::Frequency);
    assert_eq!(vector.huff_part0, Some(15));
    assert_eq!(vector.singles.len(), 14);
    assert!(vector.singles.iter().all(|s| s.delta() == 0));
    let Encoding::Huffman(icc) = &frame.ott_icc.groups[0].encoding else {
        panic!()
    };
    assert_eq!(icc.coding_scheme, Scheme::TwoDimensional);
    let vector = &icc.vectors[0];
    assert_eq!(vector.lav_idx, Some(0));
    assert_eq!(vector.huff_part0, Some(0));
    assert_eq!(vector.paired.pairs.len(), 7);
    assert!(
        vector
            .paired
            .pairs
            .iter()
            .all(|p| p.deltas() == Some([0, 0]))
    );
    for (path, lo, hi) in [
        ("ott_cld.set_mode[0].bs_data_mode", 75, 77),
        ("huff_part0", 83, 87),
        ("bs_smooth_mode", 122, 124),
        ("spatial_alignment", 124, 128),
        ("extension_payload[1].extension_type", 128, 132),
    ] {
        let node = report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path}"));
        assert_eq!(
            (node.span.start, node.span.end),
            (pos(lo), pos(hi)),
            "{path}"
        );
        assert_eq!(report.tree.node_at_bit(pos(lo)), BitHit::Node(node.id));
    }
    for i in 0..=bytes.len() {
        let mut split = VecDeque::with_capacity(bytes.len());
        split.resize(bytes.len() - i, 0);
        split.extend(&bytes[..i]);
        split.drain(..bytes.len() - i);
        split.extend(&bytes[i..]);
        let mut c = ByteReader::new(split);
        assert_eq!(
            RawDataBlock::decode_wire_with(&mut c, &reader)
                .unwrap()
                .extensions,
            block.extensions
        );
        assert_eq!(c.remaining(), 0);
    }
}

#[test]
fn paired_indices_are_interleaved_but_smoothing_uses_its_own_stride() {
    let frame = parse(ASC, &[0x93, 0x5f, 0x70, 0x78, 0xdf, 0x5e, 0xd6]);
    assert_eq!(frame.bs_param_slot, [7, 15]);
    let [group] = frame.ott_cld.groups.as_slice() else {
        panic!()
    };
    assert_eq!(group.bs_freq_res_stride, Stride::All);
    let Encoding::Pcm(pcm) = &group.encoding else {
        panic!()
    };
    assert_eq!(pcm.pcm_value, [vec![0], vec![30]]);
    assert_eq!(
        frame.ott_icc.bs_data_mode,
        [DataMode::Default, DataMode::New]
    );
    let group = &frame.ott_icc.groups[0];
    assert!(group.bs_quant_coarse);
    let Encoding::Pcm(pcm) = &group.encoding else {
        panic!()
    };
    assert_eq!(pcm.pcm_value, [vec![2]]);
    let tail = frame.tail.unwrap();
    let [first, second] = tail.smoothing.as_slice() else {
        panic!()
    };
    assert_eq!(first.bs_smooth_mode, SmoothMode::All);
    assert_eq!(first.bs_smooth_time, Some(3));
    assert_eq!(second.bs_smooth_mode, SmoothMode::Selected);
    assert_eq!(second.bs_freq_res_stride_smg, Some(Stride::Five));
    assert_eq!(second.bs_smg_data, [true, false, true, true, false]);
}

#[test]
fn escape_symbols_follow_all_frequency_pairs_and_stay_inside_the_frame() {
    // ICC, five groups. LAV 5. The first pair escapes. The second is
    // zero. Packed value 61 represents (5, 6) in radix 11.
    let frame = parse(ASC, &[0x93, 0x06, 0x47, 0x7b, 0x77, 0xfc, 0x7a, 0x00]);
    let Encoding::Huffman(icc) = &frame.ott_icc.groups[0].encoding else {
        panic!()
    };
    let vector = &icc.vectors[0];
    assert_eq!(vector.lav_idx, Some(2));
    assert_eq!(vector.paired.pairs[0].huff_2d, PairSymbol::Escape);
    assert_eq!(vector.paired.pairs[1].deltas(), Some([0, 0]));
    assert_eq!(vector.paired.escape_pcm, [[0, 1]]);
    assert_eq!(
        frame.ott_icc.indices[0].values().unwrap(),
        [&[0; 8][..], &[1; 15]].concat()
    );
}

#[test]
fn temporal_shapes_and_arbitrary_downmix_use_the_active_stereo_config() {
    let mut config = ASC.to_vec();
    // The stereo configuration starts at bit 71. Only the two shaping
    // bits or the downmix flag change. The downmix and SBR bits are fixed.
    config[9] |= 0x02;
    let t = parse(&config, &[0x93, 0x00, 0x50])
        .tail
        .unwrap()
        .temporal
        .unwrap();
    assert_eq!(t.bs_temp_shape_enable_channel, [false, true]);
    assert!(t.runs.iter().all(Vec::is_empty));
    config[9] = ASC[9] | 0x04;
    let t = parse(&config, &[0x93, 0x00, 0x6f, 0x78])
        .tail
        .unwrap()
        .temporal
        .unwrap();
    assert_eq!(t.bs_temp_shape_enable_channel, [true, false]);
    assert_eq!(
        t.runs[0]
            .iter()
            .map(|x| x.bs_env_shape_data)
            .collect::<Vec<_>>(),
        [(2, 8), (2, 8)]
    );
    assert!(t.runs[1].is_empty());
    config[9] = ASC[9] | 0x40;
    let gain = parse(&config, &[0x93, 0x00, 0x00])
        .tail
        .unwrap()
        .arbitrary_downmix
        .unwrap();
    assert_eq!(gain.bs_data_mode, [DataMode::Default]);
}

#[test]
fn a_short_smoothing_mode_preserves_the_ott_end_and_never_uses_er_alignment() {
    // The original AudioToolbox packet 13 ends at the ICC time delta.
    // Move just its extension after the same unaligned SBR fixture.
    let asc = AudioSpecificConfig::parse(ASC).unwrap();
    let mut reader = RawInspector::try_new(&asc).unwrap();
    let bytes = packet(&[0x93, 0x18, 0x21, 0x61, 0x12, 0x49, 0x84, 0x91, 0x23, 0x34]);
    let report = reader.inspect(bytes.clone());
    let mut cursor = ByteReader::from_bytes(bytes);
    let plain = RawDataBlock::decode_wire_with(&mut cursor, &reader).unwrap();
    assert_eq!(plain.extensions, report.parsed.unwrap().extensions);
    assert_eq!(cursor.remaining(), 0);
    let data = plain.extensions[0].ld_spatial.as_ref().unwrap();
    assert_eq!(data.spatial_payload, 159..159);
    assert!(report.tree.is_partial());
    assert!(report.tree.coverage().is_partial());
    let frame = data.spatial_frame.as_ref().unwrap();
    let missing = frame.tail.as_ref().unwrap_err();
    assert_eq!((missing.bit, missing.remaining), (159, 0));
    assert_eq!(report.tree.diagnostics.len(), 1);
    let diagnostic = &report.tree.diagnostics[0];
    assert_eq!(diagnostic.span.start, pos(159));
    assert_eq!(diagnostic.span.wire_bits(), 0);
    assert_eq!(
        report
            .tree
            .find_by_path("byte_alignment")
            .unwrap()
            .span
            .start,
        pos(159)
    );
    assert!(report.tree.find_by_path("bs_smooth_mode").is_none());
    assert!(report.tree.find_by_path("spatial_payload").is_none());

    // A lone set bit cannot be the abbreviated zero suffix.
    let nonzero = packet(&[0x93, 0x2e, 0x61]);
    let report = reader.inspect(nonzero.clone());
    let error = reader.advance(nonzero).unwrap_err();
    assert_eq!(report.parsed.unwrap_err().to_string(), error.to_string());
    assert!(matches!(
        error,
        DecodeError::Invalid {
            field: "bs_smooth_mode",
            bit: 102,
            ..
        }
    ));
    assert_eq!(report.tree.diagnostics[0].span.start, pos(102));
}

#[test]
fn independent_default_supplies_the_second_slots_predictor() {
    // MODE_212, 23 bands. The first CLD slot resets the predictor. The
    // only transmitted group belongs to slot 1 and has a direction bit.
    // FDK-AAC 2.0.3 produces [0,-5] then [0,5] for these two frames.
    let config = AudioSpecificConfig::parse(ASC).unwrap();
    let reader = RawInspector::try_new(&config).unwrap();
    for (tail, direction) in [
        ([0x93, 0x66, 0x6b, 0xe8, 0x80], Direction::Time),
        ([0x93, 0x66, 0x60, 0x44, 0x00], Direction::Frequency),
    ] {
        let bytes = packet(&tail);
        let frame = parse(ASC, &tail);
        assert!(frame.bs_independency_flag);
        assert_eq!(
            frame.ott_cld.bs_data_mode,
            [DataMode::Default, DataMode::New]
        );
        let Encoding::Huffman(d) = &frame.ott_cld.groups[0].encoding else {
            panic!()
        };
        let v = &d.vectors[0];
        assert_eq!(v.diff_type, direction);
        match direction {
            Direction::Time => assert_eq!(v.singles[0].delta(), -5),
            Direction::Frequency => assert_eq!(v.huff_part0, Some(20)),
        }
        assert_eq!(
            frame.ott_icc.bs_data_mode,
            [DataMode::Default, DataMode::Keep]
        );
        let report = reader.inspect(bytes.clone());
        let mut plain = ByteReader::from_bytes(bytes);
        assert_eq!(
            RawDataBlock::decode_wire_with(&mut plain, &reader)
                .unwrap()
                .extensions,
            report.parsed.unwrap().extensions
        );
        let bit = report.tree.find_by_path("direction[0].diff_type").unwrap();
        assert_eq!((bit.span.start, bit.span.end), (pos(99), pos(100)));
        assert_eq!(bit.value, SyntaxValue::UInt(direction as u64));
    }
}

#[test]
fn a_truncated_prefix_cannot_observe_the_er_alignment_bit() {
    // Five bits of the CLD initial code remain. The next physical bit
    // belongs to the enclosing AAC alignment and is outside the extension.
    let config = AudioSpecificConfig::parse(ASC).unwrap();
    let mut reader = RawInspector::try_new(&config).unwrap();
    let mut bytes = packet(&[0x93, 0x39, 0x9b]).to_vec();
    let mut errors = Vec::new();
    for alignment in [0, 1] {
        *bytes.last_mut().unwrap() |= alignment;
        let data = Bytes::copy_from_slice(&bytes);
        let report = reader.inspect(data.clone());
        let error = reader.advance(data).unwrap_err();
        assert!(
            matches!(
                error,
                DecodeError::Invalid {
                    field: "huff_part0",
                    bit: 98,
                    ..
                }
            ),
            "{error}"
        );
        assert_eq!(error.to_string(), report.parsed.unwrap_err().to_string());
        errors.push((error.to_string(), report.tree.diagnostics));
    }
    assert_eq!(errors[0], errors[1]);
}

#[test]
fn invalid_parameter_symbols_point_at_the_decisive_field() {
    for (tail, field, offset) in [
        (&[0x93, 0x1c][..], "bs_data_pair", 13),
        (&[0x93, 0x19, 0xfe][..], "pcm_value", 18),
        (&[0x93, 0x10][..], "bs_data_mode", 11),
        // A coarse CLD index has only fifteen values, even in a fine book.
        (&[0x93, 0x3b, 0x88, 0x00][..], "huff_part0", 19),
        (
            &[0x93, 0x06, 0x47, 0x7b, 0x77, 0xfc, 0xf2, 0x00][..],
            "escape_pcm",
            48,
        ),
        (&[0x93, 0x00, 0x65, 0xef, 0x00][..], "bs_env_shape_data", 28),
    ] {
        let mut config = ASC.to_vec();
        if field == "bs_env_shape_data" {
            config[9] |= 0x04;
        }
        let asc = AudioSpecificConfig::parse(&config).unwrap();
        let mut reader = RawInspector::try_new(&asc).unwrap();
        let bytes = packet(tail);
        let report = reader.inspect(bytes.clone());
        let error = report.parsed.unwrap_err();
        assert_eq!(
            error.to_string(),
            reader.advance(bytes).unwrap_err().to_string()
        );
        assert!(
            matches!(error,DecodeError::Invalid{field:f,bit,..} if f==field && bit==79+offset),
            "{field}: {error}"
        );
        let node = report
            .tree
            .nodes
            .iter()
            .find(|n| n.status == NodeStatus::Invalid && n.span.start == pos(79 + offset as u32))
            .unwrap_or_else(|| panic!("missing invalid {field}"));
        assert_eq!(report.tree.diagnostics[0].span, node.span);
    }
}
