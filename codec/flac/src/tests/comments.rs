use super::{EXAMPLE, check_record};
use crate::{AudioFormat, ChannelMask, Comment, FlacError, Speaker::*, StreamInfo, VorbisComment};
use bytes::Bytes;
use wire_codec::{
    BitHit, BitPos, FieldRole, NodeStatus, SyntaxValue, WireCodecError, WireDecode, WireInspect,
};
use yams_diagnostics::{DiagnosticReport, find_source};

fn block(fields: &[&str]) -> Bytes {
    let mut bytes = b"\x01\0\0\0v".to_vec();
    bytes.extend((fields.len() as u32).to_le_bytes());
    for text in fields {
        bytes.extend((text.len() as u32).to_le_bytes());
        bytes.extend(text.as_bytes());
    }
    bytes.into()
}

fn format(channels: u8) -> AudioFormat {
    let mut info = EXAMPLE[8..42].to_vec();
    info[12] = (info[12] & !0x0e) | ((channels - 1) << 1);
    StreamInfo::decode_exact(&info[..])
        .unwrap()
        .audio_format()
        .unwrap()
}

#[test]
fn flac_fields_keep_case_delimiters_and_the_original_mask_text() {
    let raw = block(&[
        "A~=π=3",
        "waveformatextensible_channel_mask=0X00005003",
        "A~=v",
    ]);
    let (tags, tree) = check_record::<VorbisComment>(&raw);
    assert_eq!(tags.vendor(), "v");
    let fields = tags.comments();
    assert_eq!(fields.len(), 3);
    assert_eq!((fields[0].name(), fields[0].value()), ("A~", "π=3"));
    assert_eq!(fields[1].value(), "0X00005003");
    assert_eq!(fields[1].channel_mask().unwrap().bits(), 0x5003);
    assert_eq!(fields[0].name(), fields[2].name());
    assert_eq!(
        format(4)
            .channel_layout(tags.channel_mask().unwrap())
            .unwrap(),
        [FrontLeft, FrontRight, TopFrontLeft, TopFrontRight]
    );
    let field = tree.find_by_path("entries[1].data.comment.value").unwrap();
    assert_eq!(&raw[field.span.byte_range()], b"0X00005003");
    assert_eq!(field.value, SyntaxValue::UInt(0x5003));
    assert_eq!(tree.node_at_bit(field.span.start), BitHit::Node(field.id));
    assert_eq!(
        tree.find_by_path("entries[0].data").unwrap().role(),
        FieldRole::Stored
    );
    let eq = tree
        .find_by_path("entries[0].data.comment.delimiter")
        .unwrap();
    assert_eq!(eq.span.byte_range(), 15..16);
    assert_eq!(tree.node_at_bit(BitPos::new(15, 7)), BitHit::Node(eq.id));
    assert_eq!(
        &raw[tree
            .find_by_path("entries[0].data.comment.value")
            .unwrap()
            .span
            .byte_range()],
        "π=3".as_bytes()
    );
}

#[test]
fn implicit_order_and_explicit_partial_masks_are_distinct() {
    let defaults: &[&[_]] = &[
        &[Mono],
        &[FrontLeft, FrontRight],
        &[FrontLeft, FrontRight, FrontCenter],
        &[FrontLeft, FrontRight, BackLeft, BackRight],
        &[FrontLeft, FrontRight, FrontCenter, BackLeft, BackRight],
        &[FrontLeft, FrontRight, FrontCenter, Lfe, BackLeft, BackRight],
        &[
            FrontLeft,
            FrontRight,
            FrontCenter,
            Lfe,
            BackCenter,
            SideLeft,
            SideRight,
        ],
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
    ];
    for (index, expected) in defaults.iter().enumerate() {
        let audio = format(index as u8 + 1);
        assert_eq!(audio.channel_layout(None).unwrap(), *expected);
        assert_eq!(
            audio
                .channel_layout(Some(ChannelMask::from_bits(0)))
                .unwrap(),
            vec![Unassigned; index + 1]
        );
    }
    let mask = |bits| Some(ChannelMask::from_bits(bits));
    assert_eq!(format(1).channel_layout(mask(8)).unwrap(), [Lfe]);
    assert_eq!(
        format(4).channel_layout(mask(3)).unwrap(),
        [FrontLeft, FrontRight, Unassigned, Unassigned]
    );
    assert_eq!(
        format(4).channel_layout(mask(0x12104)).unwrap(),
        [FrontCenter, BackCenter, TopFrontCenter, TopBackCenter]
    );
    assert!(matches!(
        format(2).channel_layout(mask(7)),
        Err(FlacError::MaskChannels { .. })
    ));
    assert!(matches!(
        format(1).channel_layout(mask(1 << 18)),
        Err(FlacError::MaskUnknown(_))
    ));
}

#[test]
fn preserve_all_declarations_and_reject_conflicting_layouts() {
    for (other, conflict) in [("0X003", false), ("0x0", true)] {
        let raw = block(&[
            "WAVEFORMATEXTENSIBLE_CHANNEL_MASK=0x3",
            &format!("waveformatextensible_channel_mask={other}"),
        ]);
        let (tags, _) = check_record::<VorbisComment>(&raw);
        assert_eq!(tags.comments().len(), 2);
        assert_eq!(
            matches!(tags.channel_mask(), Err(FlacError::MaskConflict)),
            conflict
        );
    }
}

#[test]
fn reject_bad_fields_at_their_own_value_without_disclosing_text() {
    for (bad, code) in [
        ("0x", "flac.mask_syntax"),
        ("0x+4", "flac.mask_syntax"),
        ("0X1ffffffff", "flac.mask_range"),
        ("PRIVATE", "flac.mask_syntax"),
    ] {
        let text = format!("WAVEFORMATEXTENSIBLE_CHANNEL_MASK={bad}");
        assert!(text.parse::<Comment>().is_err());
        let raw = block(&["T=PRIVATE", &text]);
        let report = VorbisComment::inspect_bytes(raw.clone());
        let node = report
            .tree
            .find_by_path("entries[1].data.comment.value")
            .unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(&raw[node.span.byte_range()], bad.as_bytes());
        for error in [
            report.parsed.unwrap_err(),
            VorbisComment::decode_exact(raw).unwrap_err(),
        ] {
            let diagnostic = DiagnosticReport::capture(&error);
            assert_eq!(diagnostic.code(), code);
            assert!(diagnostic.to_string().contains("index=1 length_offset=22"));
            assert!(!format!("{error:?} {diagnostic}").contains("PRIVATE"));
        }
    }
    let mut bad = block(&["T=test"]).to_vec();
    bad[15] = 0xff;
    let error = VorbisComment::decode_exact(&bad[..]).unwrap_err();
    assert!(find_source::<std::str::Utf8Error>(&error).is_some());
    let mut bad = block(&[]).to_vec();
    bad[5..].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        VorbisComment::decode_exact(&bad[..]),
        Err(FlacError::Wire(WireCodecError::LengthOverflow { .. }))
    ));
    let tags = VorbisComment::decode_exact(block(&["T=PRIVATE"])).unwrap();
    assert!(!format!("{tags:?} {:?}", tags.comments()).contains("PRIVATE"));
}
