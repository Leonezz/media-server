#![cfg(feature = "av2")]

use codec_av2::seq::{Av2Level, Av2Profile};
use mp4_formats::{
    av2_codec::{Av2CodecString, Av2Tier},
    boxes::{Av2CodecConfiguration, Av2SampleEntryKind, InBandAv2CodecConfigurationBox},
};
use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxValue, TextInspect, WireDecodeWith};

#[test]
fn draft_examples_use_av2_annex_a_indices_and_cover_each_input_bit() {
    for (token, entry, profile, level, tier) in [
        (
            "av02.0000M",
            Av2SampleEntryKind::Av02,
            Av2Profile::Main420Ip0,
            Av2Level::Level20,
            Av2Tier::Main,
        ),
        (
            "au02.004AH",
            Av2SampleEntryKind::Au02,
            Av2Profile::Main444Ip1,
            Av2Level::Level60,
            Av2Tier::High,
        ),
    ] {
        let expected = Av2CodecString {
            sample_entry_4cc: entry,
            max_profile_idc: profile,
            max_level_idx: level,
            max_tier: tier,
        };
        assert_eq!(token.parse::<Av2CodecString>().unwrap(), expected);
        assert_eq!(expected.to_string(), token);
        let report = Av2CodecString::inspect_text(token);
        assert_eq!(report.parsed.unwrap(), expected);
        assert!(report.tree.diagnostics.is_empty());
        assert!(!report.tree.output_budget_exhausted);
        assert_eq!(
            report.tree.root().unwrap().span.byte_range(),
            0..token.len()
        );
        for (path, range) in [
            ("sample_entry_4cc", 0..4),
            ("separator", 4..5),
            ("VERSION", 5..6),
            ("unused", 6..7),
            ("max_profile_idc", 7..8),
            ("max_level_idx", 8..9),
            ("max_tier", 9..10),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.span.byte_range(), range);
            assert_eq!(node.status, NodeStatus::Ok);
            for bit in range.start * 8..range.end * 8 {
                assert_eq!(
                    report.tree.node_at_bit(BitPos::from_total_bits(0, bit)),
                    BitHit::Node(node.id)
                );
            }
        }
        assert_eq!(
            report.tree.find_by_path("max_profile_idc").unwrap().value,
            SyntaxValue::UInt(u64::from(profile.as_u8()))
        );
        assert_eq!(
            report.tree.find_by_path("max_level_idx").unwrap().value,
            SyntaxValue::UInt(u64::from(level.as_u8()))
        );
    }
}

#[test]
fn av2_five_bit_codes_round_trip_without_claiming_reserved_capabilities() {
    const DIGITS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUV";
    for (p, &profile) in DIGITS.iter().enumerate() {
        for (l, &level) in DIGITS.iter().enumerate() {
            let token = format!("av02.00{}{}M", char::from(profile), char::from(level));
            let parsed: Av2CodecString = token.parse().unwrap();
            assert_eq!(usize::from(parsed.max_profile_idc.as_u8()), p);
            assert_eq!(usize::from(parsed.max_level_idx.as_u8()), l);
            assert_eq!(parsed.to_string(), token);
            assert_eq!(
                parsed.has_defined_limits(),
                (p <= 4 || p == 31) && (l <= 21 || l == 31)
            );
        }
    }
    for &unused in b"0123456789ABCDEF" {
        let token = format!("au02.0{}4AH", char::from(unused));
        let report = Av2CodecString::inspect_text(&token);
        assert_eq!(report.parsed.unwrap().to_string(), "au02.004AH");
        let field = report.tree.find_by_path("unused").unwrap();
        assert_eq!(token.as_bytes()[field.span.byte_range()], [unused]);
    }
}

#[test]
fn av2_incomplete_malformed_and_trailing_tokens_fail_at_the_same_field() {
    let token = "au02.004AH";
    for bad in (0..token.len()).map(|n| &token[..n]).chain([
        "av01.0000M",
        "AV02.0000M",
        "au02/004AH",
        "av02.1000M",
        "au02.0G4AH",
        "au02.0a4AH",
        "au02.00WAH",
        "au02.004WH",
        "au02.004aH",
        "av02.0000m",
        "av02.0000X",
        "av02.0000M.",
        "av02.0000M\r\n",
        "av02.0000M,mp4a.40.2",
        "av02.00界0M",
        "av界2.0000M",
        " au02.004AH",
    ]) {
        let plain = bad.parse::<Av2CodecString>().unwrap_err();
        let report = Av2CodecString::inspect_text(bad);
        let traced = report.parsed.unwrap_err();
        assert_eq!(
            (plain.field, plain.byte_offset, plain.bytes),
            (traced.field, traced.byte_offset, traced.bytes),
            "{bad:?}"
        );
        let node = report.tree.find_by_path(plain.field).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(Some(node.span.byte_range().start), plain.byte_offset);
        assert_eq!(node.span.byte_range().len(), plain.bytes);
        assert!(!report.tree.diagnostics.is_empty());
    }
}

#[test]
fn av2_declaration_uses_in_band_limits_or_a_single_unambiguous_out_of_band_sequence() {
    let config = Av2CodecConfiguration::from(InBandAv2CodecConfigurationBox {
        max_profile_idc: Av2Profile::Main444Ip1,
        max_level_idx: Av2Level::Level60,
        max_tier: true,
    });
    assert_eq!(
        Av2CodecString::from_configuration(&config)
            .unwrap()
            .to_string(),
        "au02.004AH"
    );
    let seq = &include_bytes!("../../../codec/av2/tests/data/gray.obu")[2..24];
    let av2c = |count, data: &[u8]| {
        let bytes = [&[0, count][..], data].concat();
        Av2CodecConfiguration::decode_with_exact(&bytes[..], Av2SampleEntryKind::Av02).unwrap()
    };
    assert_eq!(
        Av2CodecString::from_configuration(&av2c(0, seq))
            .unwrap()
            .to_string(),
        "av02.0000M"
    );
    assert_eq!(
        Av2CodecString::from_configuration(&av2c(1, &[seq, seq].concat())),
        None
    );
    let ops: &[u8] = &[8, 0x48, 9, 0, 0, 2, 0, 0x44, 0x40];
    assert_eq!(
        Av2CodecString::from_configuration(&av2c(1, &[ops, seq].concat())),
        Av2CodecString::from_configuration(&av2c(0, seq))
    );
    let msdo: &[u8] = &[8, 0x50, 4, 0x24, 0x40, 0, 2, 0x42, 0x70];
    assert_eq!(
        Av2CodecString::from_configuration(&av2c(1, &[msdo, seq].concat())),
        None
    );
}
