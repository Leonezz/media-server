use super::*;
use crate::adts::AdtsFrame;
use extensions::{HE, high_efficiency};

// Hand-packed fields. CRC references were obtained by polynomial long
// division on the concatenated protected bit strings with polynomial 0x18005.
// SINGLE contributes 41 bits after ID_SCE and 151 zero bits.
const ONE: &[u8] = &[
    0xff, 0xf0, 0x4c, 0x40, 0x01, 0xff, 0xfc, 0xb6, 0x8b, 0x01, 0x68, 0x00, 0x84, 0x21, 0x0e,
];
// The second block carries an additional byte-aligned DSE whose data is 0xaa.
const TWO: &[u8] = &[
    0xff, 0xf0, 0x4c, 0x40, 0x03, 0xff, 0xfd, 0x00, 0x08, 0xb8, 0x12, 0x01, 0x68, 0x00, 0x84, 0x21,
    0x0e, 0x82, 0xe7, 0x01, 0x68, 0x00, 0x84, 0x21, 0x08, 0x50, 0x10, 0xaa, 0xe0, 0xd7, 0xf4,
];
// Two copies of SINGLE's ICS: 79 bits in the CPE + 113 zeroes, then
// the 37 bits of the right ICS again + 91 zeroes.
const PAIR: &[u8] = &[
    0xff, 0xf0, 0x4c, 0x80, 0x02, 0x9f, 0xfc, 0xfd, 0xa3, 0x20, 0xb4, 0x00, 0x42, 0x10, 0x85, 0xa0,
    0x02, 0x10, 0x84, 0x38,
];

pub(super) fn unprotected(blocks: &[&[u8]], index: u8, layout: u8) -> Bytes {
    let len = 7 + blocks.iter().map(|x| x.len()).sum::<usize>();
    let mut data = vec![
        0xff,
        0xf1,
        0x40 | (index << 2) | (layout >> 2),
        (layout << 6) | (len >> 11) as u8,
        (len >> 3) as u8,
        (len as u8) << 5 | 31,
        0xfc | (blocks.len() as u8 - 1),
    ];
    for block in blocks {
        data.extend_from_slice(block);
    }
    Bytes::from(data)
}

#[test]
fn protected_blocks_share_transport_scopes_and_preserve_sample_and_wire_offsets() {
    for (bytes, layout, ranges) in [
        (ONE, 1, std::slice::from_ref(&(9..15))),
        (TWO, 1, &[11..17, 19..29][..]),
        (PAIR, 2, std::slice::from_ref(&(9..20))),
    ] {
        let packet = Bytes::from_static(bytes);
        let cfg = config(layout, false);
        let mut decoder = Decoder::new(cfg);
        let report = decoder.inspect_adts(packet.clone());
        let preview = AdtsFrame::inspect_bytes(packet.clone());
        assert_eq!(report.parsed.unwrap(), preview.parsed.unwrap());
        check_tree(&report.tree, packet.len());
        let decoded = decoder.decode_adts(packet.clone()).unwrap();
        let all = Decoder::new(cfg).decode_adts_pcm(packet.clone()).unwrap();
        let mut raw = Decoder::new(cfg);
        assert_eq!(decoded.len(), ranges.len());
        for (i, (block, range)) in decoded.iter().zip(ranges).enumerate() {
            assert_eq!(block.bytes, *range);
            assert_eq!(block.samples, i * 1024..(i + 1) * 1024);
            let samples =
                &all[block.samples.start * layout as usize..block.samples.end * layout as usize];
            let plain = raw.decode(packet.slice(range.clone())).unwrap();
            assert_eq!(samples, block.frame.pcm);
            assert_eq!(samples, plain.pcm);
            assert_eq!(plain.channels, block.frame.channels);
            let path = if ranges.len() == 1 {
                "raw_data_block".to_owned()
            } else {
                format!("block[{i}]")
            };
            let shallow = preview.tree.find_by_path(&path).unwrap();
            let deep = report.tree.find_by_path(&path).unwrap();
            assert!(AdtsFrame::is_contextual(shallow) && AdtsFrame::is_contextual(deep));
            assert_eq!(shallow.span, deep.span);
            let id = report
                .tree
                .nodes
                .iter()
                .find(|n| {
                    n.name() == "id_syn_ele" && n.span.start == BitPos::from_byte(range.start)
                })
                .unwrap();
            assert_eq!(report.tree.node_at_bit(id.span.start), BitHit::Node(id.id));
            assert_eq!(id.span.wire_bits(), 3);
        }
        assert_eq!(decoder.frame_index, ranges.len() as u64);
        if ranges.len() > 1 {
            let dse = report
                .tree
                .find_by_path("data[0].data_stream_byte")
                .unwrap();
            assert_eq!(dse.value, SyntaxValue::UInt(0xaa));
            assert_eq!(dse.span.byte_range(), 27..28);
        }
    }
}

#[test]
fn the_first_block_advances_history_even_after_a_nonzero_prefix() {
    let mut decoder = Decoder::tracking_windows(config(1, false));
    let packet = Bytes::from_static(TWO);
    let first = decoder.decode_adts(packet.clone()).unwrap();
    let second = decoder.decode_adts(packet).unwrap();
    let previous = |block: &AdtsBlock| block.frame.channels[0].windows[0].previous[0].clone();
    // The second block follows the first block and its CRC, all within
    // one physical input. The next header starts a new input.
    assert_eq!(previous(&first[1]).inputs_back, 0);
    assert_eq!(previous(&second[0]).inputs_back, 1);
    assert_eq!(previous(&second[1]).inputs_back, 0);
    let raw = decoder.inspect(Bytes::from_static(SINGLE)).parsed.unwrap();
    let pos = PayloadBlock {
        index: 0,
        bit_offset: 24,
    };
    let (_, prefixed) = decoder
        .synthesize(raw, SynthesisMode::Analyze, pos)
        .unwrap();
    let window = &prefixed.channels[0].windows[0];
    assert_eq!(
        window.previous,
        second[0].frame.channels[0].windows[0].previous
    );
    let bits = &prefixed.channels[0].bits;
    assert!(window.current.contains(&WindowInput {
        inputs_back: 0,
        bits: 24 + bits.start..24 + bits.end,
    }));
}

#[test]
fn crc_failures_keep_the_prefix_and_identify_the_offending_word() {
    for (bytes, corrupt, crc) in [(ONE, 8, 7), (TWO, 9, 9), (TWO, 17, 17), (TWO, 27, 29)] {
        let mut packet = bytes.to_vec();
        packet[corrupt] ^= 1;
        let packet = Bytes::from(packet);
        let mut decoder = Decoder::new(config(1, false));
        let plain = decoder.decode_adts_pcm(packet.clone()).unwrap_err();
        assert!(matches!(plain, DecodeError::Checksum { bit, .. } if bit == 8 * crc));
        assert_eq!(decoder.frame_index, 0);
        let report = decoder.inspect_adts(packet);
        assert_eq!(report.parsed.unwrap_err().to_string(), plain.to_string());
        assert_eq!(report.tree.diagnostics.len(), 1);
        let diagnostic = &report.tree.diagnostics[0];
        assert_eq!(diagnostic.span.byte_range(), crc..crc + 2);
        let node = &report.tree.nodes[diagnostic.node_id.index()];
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(
            node.name(),
            if crc < 11 {
                "crc_check"
            } else {
                "raw_data_block_crc"
            }
        );
        assert_eq!(
            report
                .tree
                .find_by_path("adts_fixed_header.syncword")
                .unwrap()
                .value,
            SyntaxValue::UInt(0xfff)
        );
        if crc != 9 {
            assert!(report.tree.find_by_path("tuple[0].codeword").is_some());
        }
    }
}

#[test]
fn four_unprotected_blocks_find_real_boundaries_and_share_sbr_prediction() {
    let bytes = unprotected(&HE, 7, 2);
    let mut decoder = high_efficiency();
    let report = decoder.inspect_adts(bytes.clone());
    let preview = AdtsFrame::inspect_bytes(bytes.clone());
    assert_eq!(report.parsed.unwrap(), preview.parsed.unwrap());
    assert_eq!(decoder.frame_index, 0);
    check_tree(&report.tree, bytes.len());
    let shallow = preview.tree.find_by_path("raw_data_blocks").unwrap();
    let deep = report.tree.find_by_path("raw_data_blocks").unwrap();
    assert!(AdtsFrame::is_contextual(shallow));
    assert_eq!(shallow.span, deep.span);
    let mut offset = 7;
    let all = high_efficiency().decode_adts_pcm(bytes.clone()).unwrap();
    assert_eq!(all.len(), 4 * 2048 * 2);
    let blocks = decoder.decode_adts(bytes).unwrap();
    assert_eq!(blocks.len(), HE.len());
    assert_eq!(decoder.frame_index, 4);
    assert_eq!(decoder.sample_rate(), 44100);
    let mut raw = high_efficiency();
    for (i, (block, packet)) in blocks.iter().zip(HE).enumerate() {
        let end = offset + packet.len();
        assert_eq!(block.bytes, offset..end);
        assert_eq!(block.samples, i * 2048..(i + 1) * 2048);
        let path = format!("raw_data_blocks.block[{i}].raw_data_block.elements");
        let node = report.tree.find_by_path(&path).unwrap();
        assert_eq!(node.span.byte_range(), offset..end);
        let reference = raw.decode(Bytes::from_static(packet)).unwrap();
        assert_eq!(reference.pcm, block.frame.pcm);
        assert_eq!(reference.sbr, block.frame.sbr);
        assert_eq!(&all[i * 4096..(i + 1) * 4096], block.frame.pcm);
        offset = end;
    }
}

#[test]
fn malformed_late_blocks_and_bad_boundaries_do_not_advance_the_decoder() {
    let mut decoder = Decoder::new(config(1, false));
    for n in 0..TWO.len() {
        let prefix = Bytes::from_static(&TWO[..n]);
        let error = decoder.decode_adts(prefix.clone()).unwrap_err();
        let report = decoder.inspect_adts(prefix);
        assert_eq!(error.to_string(), report.parsed.unwrap_err().to_string());
        assert_eq!(report.tree.root().unwrap().status, NodeStatus::Truncated);
    }
    let mut trailing = TWO.to_vec();
    trailing.push(0);
    let mut too_few = unprotected(&[SINGLE, SINGLE, SINGLE], 3, 1).to_vec();
    too_few[6] = 0xfd;
    let mut too_many = too_few.clone();
    too_many[6] = 0xff;
    for malformed in [trailing, too_few, too_many] {
        let bytes = Bytes::from(malformed);
        let plain = decoder.decode_adts_pcm(bytes.clone()).unwrap_err();
        let report = decoder.inspect_adts(bytes);
        assert_eq!(report.parsed.unwrap_err().to_string(), plain.to_string());
    }
    // A legal second block changes the element tag. Only synthesis rejects
    // reusing the preceding channel's overlap under another identity.
    let mut other = SINGLE.to_vec();
    other[0] ^= 2;
    let malformed = unprotected(&[SINGLE, &other], 3, 1);
    assert!(matches!(
        decoder.decode_adts(malformed),
        Err(DecodeError::Layout { .. })
    ));
    assert_eq!(decoder.frame_index, 0);
    let valid = unprotected(&[SINGLE], 3, 1);
    let fresh = Decoder::new(config(1, false))
        .decode_adts_pcm(valid.clone())
        .unwrap();
    assert_eq!(decoder.decode_adts_pcm(valid.clone()).unwrap(), fresh);
    assert!(
        Decoder::new(config(1, true))
            .decode_adts_pcm(valid.clone())
            .is_err()
    );
    assert!(
        Decoder::new(config(2, false))
            .decode_adts_pcm(valid)
            .is_err()
    );
}

#[test]
fn prediction_history_advances_per_block_and_commits_per_adts_frame() {
    use super::prediction::PREDICT;
    for (header, profile, prediction) in [
        (0x09, 0, PREDICT),
        (
            0x21,
            3,
            &[0x01, 0x68, 0x00, 0xf0, 0x01, 0xc0, 0x23, 0x80][..],
        ),
    ] {
        let asc = AudioSpecificConfig::parse(&[header, 0x88]).unwrap();
        let adts = |parts: &[&[u8]]| {
            let mut bytes = unprotected(parts, 3, 1).to_vec();
            bytes[2] = (bytes[2] & 0x3f) | (profile << 6);
            Bytes::from(bytes)
        };
        let mut cursor = Decoder::try_new(&asc).unwrap();
        let mut reference = Decoder::try_new(&asc).unwrap();
        let raw = [SINGLE, SINGLE, prediction];
        let frame = adts(&raw);
        let blocks = cursor.decode_adts(frame.clone()).unwrap();
        assert_eq!(blocks.len(), 3);
        for (i, (block, bytes)) in blocks.iter().zip(raw).enumerate() {
            assert_eq!(block.samples, 1024 * i..1024 * (i + 1));
            assert_eq!(
                block.frame.pcm,
                reference.decode_pcm(Bytes::from_static(bytes)).unwrap()
            );
        }
        let first = blocks[2].frame.channels[0].spectrum[0];
        if profile == 0 {
            assert_eq!(first, 647168.);
        } else {
            assert!(first.abs() > 1.);
        }
        let mut other = SINGLE.to_vec();
        other[0] ^= 2;
        let malformed = adts(&[SINGLE, &other]);
        assert!(matches!(
            cursor.decode_adts_pcm(malformed),
            Err(DecodeError::Layout { .. })
        ));
        assert_eq!(cursor.frame_index, 3);
        let expected = reference
            .decode_pcm(Bytes::from_static(prediction))
            .unwrap();
        assert_eq!(
            cursor.decode_adts_pcm(adts(&[prediction])).unwrap(),
            expected
        );
        cursor.reset();
        cursor.preroll_adts(frame.clone()).unwrap();
        assert_eq!(
            cursor.decode_pcm(Bytes::from_static(prediction)).unwrap(),
            expected
        );
        assert!(cursor.decode_adts(unprotected(&[SINGLE], 3, 1)).is_err());
        assert!(Decoder::new(config(1, false)).decode_adts(frame).is_err());
    }
}
