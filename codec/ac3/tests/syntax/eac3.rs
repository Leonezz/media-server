use super::*;
use codec_ac3::Eac3Config;

#[path = "eac3_packet.rs"]
mod packet;

#[cfg(feature = "decode")]
#[path = "eac3_decode.rs"]
mod native;

#[test]
fn dec3_covers_each_stream_and_preserves_unassigned_extension_bytes() {
    // EC3SpecificBox bodies from an FFmpeg 48 kHz mono movie and an
    // independently packed two-service record with extra speaker locations.
    static MONO_CONFIG: &[u8] = &[0x02, 0, 0x20, 0x02, 0];
    static MULTI: &[u8] = &[0x14, 1, 0x20, 0x0f, 0x03, 0x05, 0x20, 0x84, 0];
    for raw in [MONO_CONFIG, MULTI] {
        truncated::<Eac3Config>(raw);
        let bytes = Bytes::from_static(raw);
        let report = Eac3Config::inspect_bytes(bytes.clone());
        let cfg = report.parsed.unwrap();
        assert_eq!(cfg, Eac3Config::decode_exact(bytes.clone()).unwrap());
        assert_eq!(cfg.encode_to_bytes().unwrap(), bytes);
        coverage(&report.tree, raw.len());
        field(
            &report.tree,
            "fields.stream[0].bsid",
            18,
            5,
            SyntaxValue::UInt(16),
        );
        if raw == MONO_CONFIG {
            assert_eq!(cfg.data_rate_kbps(), 64);
            assert_eq!(cfg.streams().len(), 1);
            assert_eq!(cfg.streams()[0].channels(), 1);
            assert_eq!(cfg.streams()[0].sample_rate(), 48_000);
            assert_eq!(cfg.complexity_index(), None);
        } else {
            assert_eq!(cfg.data_rate_kbps(), 640);
            assert_eq!(cfg.streams().len(), 2);
            assert_eq!(cfg.streams()[0].dependent_substreams, 1);
            assert_eq!(cfg.streams()[0].channel_locations.unwrap().bits(), 0x105);
            assert_eq!(cfg.streams()[0].channels(), 6);
            assert!(cfg.streams()[1].associated_service);
            assert_eq!(cfg.streams()[1].sample_rate(), 48_000);
            field(
                &report.tree,
                "fields.stream[0].chan_loc",
                39,
                9,
                SyntaxValue::UInt(0x105),
            );
            field(
                &report.tree,
                "fields.stream[1].fscod",
                48,
                2,
                SyntaxValue::UInt(0),
            );
        }
    }
    for suffix in [&[1, 16, 0xde, 0xad][..], &[0, 0xaa], &[0]] {
        let raw = Bytes::from([MULTI, suffix].concat());
        let report = Eac3Config::inspect_bytes(raw.clone());
        let cfg = report.parsed.unwrap();
        assert_eq!(cfg.complexity_index(), (suffix[0] == 1).then_some(16));
        assert_eq!(cfg.encode_to_bytes().unwrap(), raw);
        coverage(&report.tree, raw.len());
        field(
            &report.tree,
            "extension.flag_ec3_extension_type_a",
            79,
            1,
            SyntaxValue::Bool(suffix[0] == 1),
        );
    }
}

#[test]
fn dec3_rejects_impossible_dependent_counts_and_mixed_clocks() {
    for (raw, path) in [
        (
            &[0x14, 0, 0x20, 0x0f, 0x12, 0][..],
            "fields.stream[0].num_dep_sub",
        ),
        (
            &[0x14, 1, 0x20, 0x0f, 0, 0x60, 0x84, 0][..],
            "fields.stream[1].fscod",
        ),
    ] {
        let report = Eac3Config::inspect_slice(raw);
        assert!(Eac3Config::decode_exact(raw).is_err() && report.parsed.is_err());
        let bad = report.tree.find_by_path(path).unwrap();
        assert_eq!(bad.status, NodeStatus::Invalid);
        assert_eq!(report.tree.diagnostics[0].node_id, bad.id);
    }
}

#[test]
fn invalid_dec3_fields_have_the_same_failure_location_in_the_public_grammar() {
    for (offset, value, path) in [
        (2, 0xe0, "fields.stream[0].fscod"),
        (2, 0x10, "fields.stream[0].bsid"),
        (2, 0x21, "fields.stream[0].reserved"),
        (4, 0x20, "fields.stream[0].reserved_2"),
        (4, 1, "fields.stream[0].reserved_3"),
        (6, 17, "complexity_index_type_a"),
    ] {
        let mut raw = vec![0x02, 0, 0x20, 0x02, 0, 1, 16];
        raw[offset] = value;
        let input = Bytes::from(raw);
        let report = Eac3Config::inspect_bytes(input.clone());
        assert!(report.parsed.is_err() && Eac3Config::decode_exact(input).is_err());
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(report.tree.diagnostics[0].node_id, node.id);
    }
    let short = Bytes::from_static(&[0x02, 0, 0x20, 2, 0, 1]);
    let report = Eac3Config::inspect_bytes(short.clone());
    assert!(Eac3Config::decode_exact(short).is_err());
    assert!(report.parsed.is_err());
    assert_eq!(
        report
            .tree
            .find_by_path("complexity_index_type_a")
            .unwrap()
            .status,
        NodeStatus::Truncated
    );
}

// First syncframe of the mono E-AC-3 track in the existing audio.mp4 fixture.
const ENHANCED: &[u8] = &[
    0x0b, 0x77, 0x00, 0x7f, 0x32, 0x87, 0xc0, 0x00, 0x21, 0x05, 0x70, 0x20, 0xc6, 0x3b, 0x43, 0x86,
    0xfd, 0xf3, 0xe8, 0x6f, 0x9f, 0x05, 0x37, 0xe7, 0x0b, 0xec, 0xc3, 0x8e, 0x6e, 0x03, 0x81, 0x63,
    0xca, 0xbd, 0x80, 0xde, 0x33, 0x76, 0xee, 0xe4, 0xcc, 0xd3, 0xb4, 0xd7, 0x1d, 0x20, 0xe9, 0x65,
    0x25, 0x5b, 0x86, 0xd0, 0xd1, 0x0b, 0x57, 0x1d, 0x2b, 0x3c, 0x14, 0xce, 0x28, 0xd1, 0x70, 0xaa,
    0x1d, 0xb8, 0x91, 0x6f, 0x14, 0xe3, 0x6b, 0xf4, 0x55, 0x2d, 0x4d, 0xad, 0x25, 0x2e, 0x18, 0x0f,
    0x7f, 0x28, 0x8c, 0x6f, 0x59, 0x8b, 0x67, 0x7a, 0x09, 0x5f, 0x9a, 0xc8, 0xae, 0xd8, 0x69, 0xed,
    0xc6, 0x9f, 0x62, 0x2d, 0x8e, 0x64, 0x26, 0x42, 0x66, 0x1e, 0x65, 0xd6, 0x65, 0xb9, 0x80, 0xe5,
    0xfb, 0x91, 0x06, 0x39, 0xdf, 0xe7, 0x5a, 0xf5, 0xdf, 0xb8, 0xe0, 0x96, 0xd9, 0x74, 0x92, 0x1e,
    0x71, 0x39, 0xac, 0xed, 0x58, 0x8d, 0xf0, 0x9c, 0xe0, 0x26, 0xda, 0x73, 0xd7, 0x59, 0xf9, 0x39,
    0xac, 0xbe, 0x46, 0x2c, 0xb0, 0xb8, 0x1c, 0x09, 0xd5, 0xeb, 0xd5, 0x73, 0xf0, 0xd3, 0x8e, 0xa9,
    0xb0, 0x57, 0xbe, 0x2d, 0xa4, 0x53, 0x66, 0xcb, 0x5c, 0x04, 0x40, 0xe7, 0xa3, 0x9f, 0x50, 0x1a,
    0x9d, 0x8a, 0x67, 0xc8, 0x5a, 0xed, 0x68, 0xd6, 0xc0, 0xab, 0x7d, 0x85, 0x46, 0xe5, 0x17, 0x33,
    0x42, 0xfb, 0xf6, 0x9c, 0x5f, 0x25, 0xb3, 0xe9, 0xcb, 0x00, 0x23, 0xe3, 0x75, 0x4e, 0x0a, 0x43,
    0x81, 0x3a, 0xbd, 0x7a, 0xae, 0x7e, 0x1a, 0x71, 0xd5, 0x36, 0x0a, 0xf7, 0xc5, 0xb4, 0x8a, 0x6c,
    0xd9, 0x6b, 0x80, 0x88, 0x1c, 0xf4, 0x73, 0xea, 0x03, 0x53, 0xb1, 0x4c, 0xf9, 0x0b, 0x5d, 0xad,
    0x1a, 0xd8, 0x15, 0x6f, 0xb0, 0xa8, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07, 0x7d,
];

#[test]
fn enhanced_framing_is_distinct_from_ac3_and_complete_at_each_bit() {
    use codec_ac3::Eac3Frame;
    let raw = Bytes::from_static(ENHANCED);
    let report = Eac3Frame::inspect_bytes(raw.clone());
    let frame = report.parsed.unwrap();
    assert_eq!(frame, Eac3Frame::decode_exact(raw.clone()).unwrap());
    assert_eq!(frame.frame_size(), 256);
    assert_eq!(frame.substream_id(), 0);
    assert_eq!(frame.sample_rate(), 48_000);
    assert_eq!(frame.blocks(), 6);
    assert_eq!(frame.channels(), 1);
    assert_eq!(frame.samples_per_frame(), 1536);
    assert_eq!(frame.bsi().bsid, 16);
    assert_eq!(frame.bsi().dialnorm, 31);
    assert_eq!(frame.crc2(), 0x077d);
    frame.validate_crc().unwrap();
    coverage(&report.tree, raw.len());
    for (name, start, bits, value) in [
        ("header.codes.strmtyp", 16, 2, 0),
        ("header.codes.frmsiz", 21, 11, 127),
        ("body.bits.bsi.fscod", 32, 2, 0),
        ("body.bits.bsi.numblkscod", 34, 2, 3),
        ("body.bits.bsi.bsid", 40, 5, 16),
        ("body.bits.bsi.dialnorm", 45, 5, 31),
        ("crc2", 2032, 16, 0x077d),
    ] {
        field(&report.tree, name, start, bits, SyntaxValue::UInt(value));
    }
    for n in 0..raw.len() {
        let probe = Eac3Frame::peek_frame_len(&raw[..n]).unwrap();
        assert_eq!(probe, (n >= 6).then_some(256));
    }
    truncated::<Eac3Frame>(ENHANCED);
    let split = crate::split_buffer(&raw, 128);
    assert!(!split.as_slices().1.is_empty());
    assert_eq!(Eac3Frame::decode_exact(split).unwrap(), frame);
    let extended = [ENHANCED, MONO].concat();
    assert_eq!(
        Eac3Frame::decode_prefix(extended.as_slice()).unwrap(),
        (frame, MONO.as_slice())
    );
    assert!(Eac3Frame::decode_exact(extended.as_slice()).is_err());
    assert!(Eac3Frame::inspect_bytes(extended.into()).parsed.is_err());
    assert!(Ac3Frame::decode_exact(ENHANCED).is_err());
    assert!(Eac3Frame::decode_exact(MONO.as_slice()).is_err());
    assert!(Eac3Frame::peek_frame_len(MONO).is_err());
    let mut damaged = ENHANCED.to_vec();
    damaged[71] ^= 1;
    let bad = Eac3Frame::inspect_bytes(damaged.into());
    assert!(matches!(
        bad.parsed.unwrap().validate_crc(),
        Err(Ac3Error::Crc { part: 2, .. })
    ));
    assert_eq!(
        bad.tree.find_by_path("crc2_valid").unwrap().value,
        SyntaxValue::Bool(false)
    );
}

fn metadata_frame(
    kind: u8,
    id: u8,
    blocks: u8,
    mode: u8,
    fill: impl FnOnce(&mut MsbBitWriter),
) -> Vec<u8> {
    sized_frame(64, kind, id, blocks, mode, fill)
}

fn sized_frame(
    size: usize,
    kind: u8,
    id: u8,
    blocks: u8,
    mode: u8,
    fill: impl FnOnce(&mut MsbBitWriter),
) -> Vec<u8> {
    sized_frame_with_layout(size, kind, id, blocks, (mode, false), fill)
}

fn sized_frame_with_layout(
    size: usize,
    kind: u8,
    id: u8,
    blocks: u8,
    (mode, lfe): (u8, bool),
    fill: impl FnOnce(&mut MsbBitWriter),
) -> Vec<u8> {
    let mut b = MsbBitWriter::new();
    for (bits, value) in [
        (2, 0),
        (2, blocks),
        (3, mode),
        (1, u8::from(lfe)),
        (5, 16),
        (5, 31),
        (1, 0),
    ] {
        b.write_bits(bits, value.into()).unwrap();
    }
    fill(&mut b);
    assert!(size.is_multiple_of(2) && (8..=4096).contains(&size));
    let words = (size / 2 - 1) as u16;
    let mut raw = vec![
        0x0b,
        0x77,
        kind << 6 | id << 3 | (words >> 8) as u8,
        words as u8,
    ];
    raw.extend(b.into_vec());
    assert!(raw.len() <= size - 4);
    raw.resize(size - 2, 0);
    let mut check = 0u16;
    for &v in &raw[2..] {
        check ^= u16::from(v) << 8;
        for _ in 0..8 {
            check = if check & 0x8000 == 0 {
                check << 1
            } else {
                (check << 1) ^ 0x8005
            };
        }
    }
    raw.extend(check.to_be_bytes());
    raw
}

#[test]
fn short_syncframes_dual_mono_and_extension_have_independent_boundaries() {
    use codec_ac3::{Eac3Frame, Eac3StreamType};
    for (code, count) in [(0, 1), (1, 2), (2, 3), (3, 6)] {
        let raw = metadata_frame(0, 0, code, 0, |b| {
            b.write_bits(5, 21).unwrap();
            b.write_bit(true);
            b.write_bits(8, 0x7a).unwrap();
            b.write_bit(true); // mixing metadata
            b.write_bits(3, 0).unwrap(); // no programme scaling
            b.write_bits(2, 3).unwrap();
            b.write_bits(5, 0).unwrap(); // two bytes of controls
            b.write_bits(16, 0).unwrap();
            b.write_bits(2, 0).unwrap(); // no pan
            b.write_bit(true);
            for index in 0..count {
                if count > 1 {
                    b.write_bit(true);
                }
                b.write_bits(5, index.into()).unwrap();
            }
            b.write_bit(true); // informational metadata
            b.write_bits(3, 5).unwrap();
            b.write_bits(5, 0).unwrap();
            if code != 3 {
                b.write_bit(true);
            }
            b.write_bit(true); // three bytes of additional BSI
            b.write_bits(6, 2).unwrap();
            b.write_bytes(&[1, 12, 0xfe]).unwrap();
        });
        let report = Eac3Frame::inspect_slice(&raw);
        let frame = report.parsed.unwrap();
        frame.validate_crc().unwrap();
        coverage(&report.tree, 64);
        assert_eq!(frame.stream_type(), Eac3StreamType::Independent);
        assert_eq!(frame.blocks(), count);
        assert_eq!(frame.samples_per_frame(), u32::from(count) * 256);
        assert_eq!(frame.bsi().convsync, (code != 3).then_some(true));
        assert_eq!(frame.bsi().bsmod, Some(5));
        assert_eq!(frame.bsi().dialnorm2, Some(21));
        assert_eq!(frame.bsi().compr2, Some(0x7a));
        assert_eq!(frame.bsi().complexity_index_type_a, Some(12));
        assert!(
            report
                .tree
                .find_by_path("body.bits.bsi.addbsi.extra[2].addbsi_byte")
                .is_some()
        );
        truncated::<Eac3Frame>(&raw);
    }
}

#[test]
fn dependent_and_converted_frames_keep_their_own_conditional_metadata() {
    use codec_ac3::{Eac3Frame, Eac3StreamType};
    for kind in [1, 2] {
        let raw = metadata_frame(kind, 2, 3, 2, |b| {
            if kind == 1 {
                b.write_bit(true);
                b.write_bits(16, 0xa000).unwrap();
            }
            b.write_bit(false);
            b.write_bit(false);
            if kind == 2 {
                b.write_bits(6, 17).unwrap();
            }
            b.write_bit(false);
        });
        let report = Eac3Frame::inspect_slice(&raw);
        let frame = report.parsed.unwrap();
        frame.validate_crc().unwrap();
        coverage(&report.tree, 64);
        assert_eq!(
            frame.stream_type(),
            if kind == 1 {
                Eac3StreamType::Dependent
            } else {
                Eac3StreamType::Converted
            }
        );
        assert_eq!(frame.substream_id(), 2);
        assert_eq!(
            frame.bsi().chanmap.map(|map| map.bits()),
            (kind == 1).then_some(0xa000)
        );
        assert_eq!(
            report
                .tree
                .find_by_path("body.bits.bsi.frmsizecod")
                .is_some(),
            kind == 2
        );
    }
}

#[test]
fn illegal_sync_fields_and_auxiliary_overrun_point_at_the_offending_bits() {
    use codec_ac3::Eac3Frame;
    for (i, v, path) in [
        (2, 0xc0, "header.codes.strmtyp"),
        (3, 2, "header.codes.frmsiz"),
        (4, 0xf2, "body.bits.bsi.fscod"),
        (5, 0x50, "body.bits.bsi.bsid"),
        (252, 0xff, "body.bits.auxdata.auxdatal"),
    ] {
        let mut data = ENHANCED.to_vec();
        data[i] = v;
        if i == 252 {
            data[253] = 0xfe;
        }
        let report = Eac3Frame::inspect_slice(&data);
        assert!(report.parsed.is_err());
        assert!(Eac3Frame::decode_exact(data.as_slice()).is_err());
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.id, report.tree.diagnostics[0].node_id);
    }
}
