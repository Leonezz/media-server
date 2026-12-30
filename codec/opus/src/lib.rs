//! Normative Zero-I/O Opus codec structures built on [`wire_codec`]:
//! - **RFC 6716 §3.1**: Table of Contents (`TOC`) byte ([`toc::OpusToc`], [`toc::OpusTocConfig`], [`toc::OpusChannelMode`], [`toc::OpusMode`], [`toc::OpusBandwidth`], [`toc::OpusFrameDuration`])
//! - **RFC 6716 §3.2 & §4.2.3**: Packet framing ([`packet::OpusFramePacking`] `Codes 0..=3`, CBR/VBR, 2-byte frame length coding, padding, 120 ms bound, zero-copy [`packet::OpusPacket`], O(1) [`packet::OpusPacketSummary`], SILK LBRR In-Band FEC & DTX detection)
//! - **RFC 7845 §5.1 & RFC 8486**: Identification Header ([`head::OpusHead`], [`head::OpusHeadVersion`], [`head::Q7_8Db`], [`head::OpusChannelMapping`], [`head::VorbisSurroundLayout`], [`head::AmbisonicsLayout`])
//! - **RFC 7845 §5.2**: Comment Header ([`tags::OpusTags`], [`tags::OpusCommentTag`], R128 gain tags)
//! - **Opus in ISO BMFF §4.3.2**: `dOps` [`dops::OpusSpecificBox`]

pub mod access_unit;
#[cfg(feature = "decode")]
pub mod decode;
pub mod dops;
pub mod errors;
pub mod head;
pub mod packet;
pub mod tags;
pub mod toc;

/// Canonical Opus internal & RTP clock rate (`48_000` Hz, RFC 6716 / RFC 7587).
pub const OPUS_SAMPLE_RATE_HZ: u32 = 48_000;

#[cfg(test)]
mod tests {
    use std::num::NonZeroU8;

    use bytes::{Bytes, BytesMut};
    use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode, WireInspect};

    use crate::{
        dops::{DopsVersion, OpusSpecificBox},
        errors::OpusCodecError,
        head::{
            AmbisonicsLayout, ChannelMapEntry, DEFAULT_OPUS_PRE_SKIP, OpusChannelMapping, OpusHead,
            OpusHeadVersion, Q7_8Db, VorbisSpeaker, VorbisSurroundLayout,
        },
        packet::{
            MAX_CODED_FRAME_LEN, OpusFramePacking, OpusPacket, OpusPacketSummary,
            read_frame_length, write_frame_length,
        },
        tags::OpusTags,
        toc::{
            OpusBandwidth, OpusChannelMode, OpusFrameCountCode, OpusFrameDuration, OpusMode,
            OpusToc, OpusTocConfig,
        },
    };

    #[test]
    fn tags_retain_comment_index_offsets_and_typed_causes_without_comment_text() {
        use crate::errors::CommentIssue;
        use wire_codec::{BitHit, BitPos, NodeStatus};
        use yams_diagnostics::{DiagnosticReport, find_source};

        // Vendor "v", then two three-byte comments. The last value contains another '='.
        let good = Bytes::from_static(b"OpusTags\x01\0\0\0v\x02\0\0\0\x03\0\0\0A=1\x03\0\0\0B==");
        let report = OpusTags::inspect_bytes(good.clone());
        let tags = report.parsed.unwrap();
        assert_eq!(tags.get("b"), Some("="));
        assert_eq!(tags.encode_to_bytes().unwrap(), good);
        for split in 0..=good.len() {
            let mut buf = std::collections::VecDeque::<u8>::with_capacity(good.len());
            buf.resize(good.len() - split, 0);
            buf.extend(&good[..split]);
            buf.drain(..good.len() - split);
            buf.extend(&good[split..]);
            assert_eq!(OpusTags::decode_exact(buf).unwrap(), tags);
        }
        for (part, range) in [("field", 28..29), ("delimiter", 29..30), ("value", 30..31)] {
            let node = report
                .tree
                .find_by_path(&format!("comments[1].comment_data.comment.{part}"))
                .unwrap();
            assert_eq!(node.span.byte_range(), range);
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
        }
        for (data, path, span, code) in [
            (
                &b"\x07\0\0\0PRIVATE"[..],
                "comment_data.comment.delimiter",
                35..35,
                "opus.missing_delimiter",
            ),
            (
                b"\x08\0\0\0=PRIVATE",
                "comment_data.comment.field",
                28..28,
                "opus.empty_field",
            ),
            (
                b"\x09\0\0\0\n=PRIVATE",
                "comment_data.comment.field",
                28..29,
                "opus.invalid_field",
            ),
            (
                b"\x09\0\0\0A=PRIVAT\xff",
                "comment_data",
                28..37,
                "wire.invalid_utf8",
            ),
            (
                b"\x08\0\0\0PRIVATE",
                "comment_data",
                28..35,
                "wire.unexpected_eof",
            ),
        ] {
            let input = Bytes::from([&good[..24], data].concat());
            let report = OpusTags::inspect_bytes(input.clone());
            let bad = report
                .tree
                .find_by_path(&format!("comments[1].{path}"))
                .unwrap();
            assert_eq!(bad.span.byte_range(), span, "{path}");
            assert_eq!(
                bad.status,
                if code == "wire.unexpected_eof" {
                    NodeStatus::Truncated
                } else {
                    NodeStatus::Invalid
                }
            );
            assert_eq!(report.tree.diagnostics[0].node_id, bad.id);
            assert_eq!(report.tree.diagnostics[0].span.byte_range(), span);
            assert!(
                report
                    .tree
                    .diagnostics
                    .iter()
                    .all(|d| !d.message.contains("PRIVATE"))
            );
            let prefix = report
                .tree
                .find_by_path("comments[0].comment_data.comment.field")
                .unwrap();
            assert_eq!(
                report.tree.node_at_bit(BitPos::new(21, 0)),
                BitHit::Node(prefix.id)
            );
            for error in [
                report.parsed.unwrap_err(),
                OpusTags::decode_exact(input).unwrap_err(),
            ] {
                assert!(matches!(error, OpusCodecError::ReadComment(_)));
                let report = DiagnosticReport::capture(&error);
                assert_eq!(report.code(), code);
                assert!(report.to_string().contains("index=1 length_offset=24"));
                assert!(report.frames()[0].location().file().ends_with("tags.rs"));
                assert!(!format!("{report} {error} {error:?}").contains("PRIVATE"));
                if code == "wire.invalid_utf8" {
                    assert_eq!(
                        find_source::<std::str::Utf8Error>(&error)
                            .unwrap()
                            .valid_up_to(),
                        8
                    );
                } else if code.starts_with("opus.") {
                    assert!(find_source::<CommentIssue>(&error).is_some());
                }
            }
        }
        let mut invalid_vendor = good.to_vec();
        invalid_vendor[12] = 0xff;
        let result = OpusTags::inspect_bytes(invalid_vendor.into());
        assert!(matches!(result.parsed, Err(OpusCodecError::ReadVendor(_))));
        assert_eq!(
            result.tree.find_by_path("vendor").unwrap().status,
            NodeStatus::Invalid
        );
    }

    #[test]
    fn gain_errors_preserve_integer_causes_and_tag_writes_are_atomic() {
        use yams_diagnostics::{Diagnostic, DiagnosticReport, find_source};

        let mut tags = OpusTags::new("vendor").try_with_comment("A", "B").unwrap();
        assert_eq!(tags.r128_track_gain().unwrap(), None);
        for raw in ["+32768", "-32769", " 50", "+", "PRIVATE"] {
            tags.set_single("r128_track_gain", raw).unwrap();
            let error = tags.r128_track_gain().unwrap_err();
            assert!(matches!(
                error,
                OpusCodecError::InvalidR128GainTag { index: 1, .. }
            ));
            assert!(find_source::<std::num::ParseIntError>(&error).is_some());
            assert_eq!(error.diagnostic().unwrap().code(), "opus.r128_gain");
            assert!(!format!("{error} {error:?}").contains("PRIVATE"));
        }
        tags.set_single("r128_track_gain", "+32767").unwrap();
        assert_eq!(
            tags.r128_track_gain().unwrap(),
            Some(Q7_8Db::from_raw(i16::MAX))
        );
        tags.comments[1].field = "PRIVATE=".into();
        let mut output = BytesMut::from(&b"prefix"[..]);
        let error = tags.encode(&mut ByteWriter::new(&mut output)).unwrap_err();
        assert!(matches!(error, OpusCodecError::WriteComment(_)));
        assert_eq!(output.as_ref(), b"prefix");
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "opus.invalid_field");
        assert!(report.to_string().contains("index=1"));
        assert!(!format!("{report} {error:?}").contains("PRIVATE"));
    }

    #[test]
    fn test_toc_all_32_configs_and_256_bytes_roundtrip() {
        use wire_codec::{BitPos, InspectLabel, InspectValues, ValueKey, ValueStatus};

        assert_eq!(OpusTocConfig::TABLE.entries().len(), 32);
        assert!(OpusTocConfig::TABLE.lookup(32).is_none());
        assert_eq!(
            OpusTocConfig::TABLE.lookup(16).unwrap().summary,
            Some("CELT-only, narrowband, 2.5 ms frames.")
        );
        assert_eq!(OpusTocConfig::TABLE.refs[0].citation(), "RFC 6716 Table 2");
        for raw in 0u8..=255 {
            let toc = OpusToc::from(raw);
            let report = OpusToc::inspect_slice(&[raw]);
            assert_eq!(report.parsed.unwrap(), toc);
            for (path, start, end, code, typed) in [
                ("bits.config", 0, 5, raw >> 3, toc.config.value_info()),
                (
                    "bits.s",
                    5,
                    6,
                    (raw >> 2) & 1,
                    toc.channel_mode.value_info(),
                ),
                ("bits.c", 6, 8, raw & 3, toc.frame_count_code.value_info()),
            ] {
                let field = report.tree.find_by_path(path).unwrap();
                let item = field.value_info().unwrap();
                assert_eq!(Some(item), typed);
                assert_eq!(item.key, ValueKey::Exact(u64::from(code)));
                assert_eq!(item.status, ValueStatus::Assigned);
                assert!(item.summary.is_some());
                assert_eq!(field.meaning.as_deref(), Some(item.label));
                assert_eq!(field.span.start, BitPos::from_total_bits(0, start));
                assert_eq!(field.span.end, BitPos::from_total_bits(0, end));
            }
            assert_eq!(u8::from(toc), raw);
            let params: (OpusMode, OpusBandwidth, OpusFrameDuration) = toc.config.into();
            assert_eq!(OpusTocConfig::try_from(params).unwrap(), toc.config);
            assert_eq!(u8::from(toc.config), raw >> 3);
            let rebuilt = OpusToc::from_parameters(
                toc.mode(),
                toc.bandwidth(),
                toc.frame_duration(),
                toc.channel_mode,
                toc.frame_count_code,
            )
            .unwrap();
            assert_eq!(rebuilt, toc);
        }

        for code in 0u8..=3 {
            let fc = OpusFrameCountCode::try_from(code).unwrap();
            assert_eq!(u8::from(fc), code);
        }
        assert!(matches!(
            OpusFrameCountCode::try_from(4),
            Err(OpusCodecError::InvalidFrameCountCode(4))
        ));

        for raw in 0u8..=255 {
            let entry = ChannelMapEntry::from(raw);
            assert_eq!(u8::from(entry), raw);
        }

        assert!(matches!(
            OpusTocConfig::try_from_index(32),
            Err(OpusCodecError::InvalidTocConfigIndex(32))
        ));
        assert!(matches!(
            OpusToc::from_parameters(
                OpusMode::CeltOnly,
                OpusBandwidth::Mediumband,
                OpusFrameDuration::Ms20,
                OpusChannelMode::Stereo,
                OpusFrameCountCode::SingleFrame
            ),
            Err(OpusCodecError::UnsupportedTocConfiguration { .. })
        ));
    }

    #[test]
    fn test_rfc6716_two_byte_frame_length_coding_all_values() {
        for len in 0..=MAX_CODED_FRAME_LEN {
            let mut buf = BytesMut::with_capacity(2);
            write_frame_length(&mut ByteWriter::new(&mut buf), len).unwrap();
            assert_eq!(buf.len(), if len < 252 { 1 } else { 2 });
            let decoded = read_frame_length(&mut ByteReader::from_slice(&buf)).unwrap();
            assert_eq!(decoded, len);
        }
        let mut buf = BytesMut::new();
        assert!(matches!(
            write_frame_length(&mut ByteWriter::new(&mut buf), MAX_CODED_FRAME_LEN + 1),
            Err(OpusCodecError::FrameLengthTooLarge(1276))
        ));
    }

    #[test]
    fn test_opus_packet_codes_0_1_2_3_cbr_vbr_padding_and_zero_copy() {
        // Code 0: Single 20ms Fullband CELT stereo frame (config=31, s=1, c=0 -> 0xFC)
        let p0 = OpusPacket::from_frames(
            OpusTocConfig::CeltFb20Ms,
            OpusChannelMode::Stereo,
            vec![Bytes::from_static(b"CELT_FRAME_0")],
        )
        .unwrap();
        let b0 = p0.encode_to_bytes().unwrap();
        assert_eq!(b0[0], 0xFC);
        let summary0 = OpusPacketSummary::inspect(&b0).unwrap();
        assert_eq!(summary0.frame_count.get(), 1);
        assert_eq!(summary0.total_samples_48k(), 960);

        let d0 = OpusPacket::decode_exact(b0.clone()).unwrap();
        assert_eq!(d0, p0);
        assert_eq!(d0.frames[0].as_ptr(), unsafe { b0.as_ptr().add(1) });

        // Code 0 DTX (1-byte TOC-only packet)
        let dtx = OpusPacket::decode_exact(&[0xFC][..]).unwrap();
        assert!(dtx.is_dtx());
        assert_eq!(dtx.total_samples_48k(), 960);

        // Code 1: Two equal-sized frames (2 * 20ms = 40ms = 1920 samples)
        let p1 = OpusPacket::from_frames(
            OpusTocConfig::CeltFb20Ms,
            OpusChannelMode::Stereo,
            vec![Bytes::from_static(b"AAAA"), Bytes::from_static(b"BBBB")],
        )
        .unwrap();
        assert_eq!(p1.packing, OpusFramePacking::TwoEqualFrames);
        let b1 = p1.encode_to_bytes().unwrap();
        assert_eq!(OpusPacket::decode_exact(b1).unwrap(), p1);

        // Code 1 [R1] violation: odd remaining bytes must fail
        assert!(matches!(
            OpusPacket::decode_exact(&[0xFD, 1, 2, 3][..]),
            Err(OpusCodecError::OddCode1PayloadLength(3))
        ));

        // Code 2: Two differently-sized frames (first frame 300 bytes -> 2-byte length coding)
        let f_300 = Bytes::from(vec![0x55; 300]);
        let f_40 = Bytes::from(vec![0xAA; 40]);
        let p2 = OpusPacket::from_frames(
            OpusTocConfig::CeltFb20Ms,
            OpusChannelMode::Stereo,
            vec![f_300, f_40],
        )
        .unwrap();
        assert_eq!(p2.packing, OpusFramePacking::TwoVariableFrames);
        let b2 = p2.encode_to_bytes().unwrap();
        assert_eq!(OpusPacket::decode_exact(b2).unwrap(), p2);

        // Code 3 CBR with multi-byte padding (3 frames of 12 bytes + 300 bytes padding data)
        let p3_cbr = OpusPacket::from_frames(
            OpusTocConfig::CeltFb20Ms,
            OpusChannelMode::Stereo,
            vec![
                Bytes::from_static(b"111111111111"),
                Bytes::from_static(b"222222222222"),
                Bytes::from_static(b"333333333333"),
            ],
        )
        .unwrap()
        .with_padding_data_len(300);
        let b3_cbr = p3_cbr.encode_to_bytes().unwrap();
        let s3_cbr = OpusPacketSummary::inspect(&b3_cbr).unwrap();
        assert_eq!(s3_cbr.frame_count.get(), 3);
        assert!(!s3_cbr.is_vbr());
        assert!(s3_cbr.has_padding());
        assert_eq!(OpusPacket::decode_exact(b3_cbr).unwrap(), p3_cbr);

        // Code 3 VBR preserves `vbr = true` even when all frames happen to have identical size!
        let p3_vbr_equal = OpusPacket::with_packing(
            OpusTocConfig::HybridFb10Ms,
            OpusChannelMode::Stereo,
            OpusFramePacking::ArbitraryFrames {
                vbr: true,
                padding_data_len: Some(0),
            },
            vec![Bytes::from_static(b"ABCD"), Bytes::from_static(b"EFGH")],
        )
        .unwrap();
        let b3_vbr_eq = p3_vbr_equal.encode_to_bytes().unwrap();
        assert_eq!(OpusPacket::decode_exact(b3_vbr_eq).unwrap(), p3_vbr_equal);

        // RFC 6716 [R5]: > 120ms (3 * 60ms = 180ms = 8640 samples) must be rejected!
        assert!(matches!(
            OpusPacket::from_frames(
                OpusTocConfig::SilkWb60Ms,
                OpusChannelMode::Mono,
                vec![
                    Bytes::from_static(b"1"),
                    Bytes::from_static(b"2"),
                    Bytes::from_static(b"3")
                ],
            ),
            Err(OpusCodecError::PacketDurationExceeds120Ms {
                total_samples_48k: 8640
            })
        ));
    }

    #[test]
    fn test_silk_lbrr_inband_fec_detection() {
        let pkt_with_fec = OpusPacket::from_frames(
            OpusTocConfig::SilkWb20Ms,
            OpusChannelMode::Mono,
            vec![Bytes::from_static(&[0b1100_0000])],
        )
        .unwrap();
        assert!(pkt_with_fec.has_inband_fec());

        let pkt_without_fec = OpusPacket::from_frames(
            OpusTocConfig::SilkWb20Ms,
            OpusChannelMode::Mono,
            vec![Bytes::from_static(&[0b1000_0000])],
        )
        .unwrap();
        assert!(!pkt_without_fec.has_inband_fec());

        let pkt_celt = OpusPacket::from_frames(
            OpusTocConfig::CeltFb20Ms,
            OpusChannelMode::Stereo,
            vec![Bytes::from_static(&[0xFF, 0xFF])],
        )
        .unwrap();
        assert!(!pkt_celt.has_inband_fec());
    }

    #[test]
    fn test_rfc7845_opus_head_rfc8486_ambisonics_dops_and_opus_tags() {
        // 1. Stereo Family 0 OpusHead + Q7_8Db + dOps roundtrip
        let mut head = OpusHead::stereo_48k(DEFAULT_OPUS_PRE_SKIP);
        head.output_gain = Q7_8Db::try_from_db(-1.0).unwrap();
        assert_eq!(head.output_gain.raw(), -256);
        let encoded = head.encode_to_bytes().unwrap();
        assert_eq!(encoded.len(), 19);
        assert_eq!(OpusHead::decode_exact(encoded).unwrap(), head);

        let dops = OpusSpecificBox::from(&head);
        let dops_bytes = dops.encode_to_bytes().unwrap();
        assert_eq!(dops_bytes.len(), 11);
        let decoded_dops = OpusSpecificBox::decode_exact(dops_bytes).unwrap();
        assert_eq!(decoded_dops, dops);
        assert_eq!(OpusHead::from(&decoded_dops), head);

        // 2. 5.1 Surround Family 1 Vorbis layout + speaker table
        let surround = OpusHead::with_channels_and_sample_rate(6, 48_000, 312).unwrap();
        assert!(matches!(
            surround.channel_mapping,
            OpusChannelMapping::Family1Vorbis {
                layout: VorbisSurroundLayout::Surround5_1,
                ..
            }
        ));
        assert_eq!(
            VorbisSurroundLayout::Surround5_1.speakers().last(),
            Some(&VorbisSpeaker::Lfe)
        );
        let sur_bytes = surround.encode_to_bytes().unwrap();
        assert_eq!(OpusHead::decode_exact(sur_bytes).unwrap(), surround);

        // 3. RFC 8486 First-Order Ambisonics (FOA, order=1 -> 4 ACN channels) Family 2 & Family 3
        let foa_layout = AmbisonicsLayout {
            order: 1,
            non_diegetic_stereo: false,
        };
        let foa_head_f2 = OpusHead {
            version: OpusHeadVersion::V1,
            output_channel_count: NonZeroU8::new(4).unwrap(),
            pre_skip: 312,
            input_sample_rate: Some(OpusHead::SAMPLE_RATE_48K),
            output_gain: Q7_8Db::UNITY,
            channel_mapping: OpusChannelMapping::Family2Ambisonics {
                layout: foa_layout,
                stream_count: NonZeroU8::new(2).unwrap(),
                coupled_count: 2,
                mapping: vec![
                    ChannelMapEntry::DecodedChannel(0),
                    ChannelMapEntry::DecodedChannel(1),
                    ChannelMapEntry::DecodedChannel(2),
                    ChannelMapEntry::Silence,
                ],
            },
        };
        let f2_bytes = foa_head_f2.encode_to_bytes().unwrap();
        let f2_report = OpusHead::inspect_bytes(f2_bytes.clone());
        assert!(f2_report.is_ok(), "tree:\n{}", f2_report.tree);
        assert_eq!(
            f2_report
                .tree
                .find_by_path("magic_signature")
                .unwrap()
                .role(),
            wire_codec::FieldRole::Transient
        );
        assert_eq!(
            f2_report
                .tree
                .find_by_path("output_gain")
                .unwrap()
                .meaning
                .as_deref(),
            Some("0.00 dB")
        );
        assert_eq!(OpusHead::decode_exact(f2_bytes).unwrap(), foa_head_f2);

        // Family 3 Projection Ambisonics: C=4, N=2, M=2 => N+M=4 => 4*4 = 16 S16LE Q15 matrix entries
        let foa_head_f3 = OpusHead {
            version: OpusHeadVersion::V1,
            output_channel_count: NonZeroU8::new(4).unwrap(),
            pre_skip: 312,
            input_sample_rate: None,
            output_gain: Q7_8Db::UNITY,
            channel_mapping: OpusChannelMapping::Family3ProjectionAmbisonics {
                layout: foa_layout,
                stream_count: NonZeroU8::new(2).unwrap(),
                coupled_count: 2,
                demixing_matrix_q15: (0..16).map(|i| (i * 1024) as i16).collect(),
            },
        };
        let f3_bytes = foa_head_f3.encode_to_bytes().unwrap();
        assert_eq!(f3_bytes.len(), 19 + 2 + 16 * 2);
        assert_eq!(OpusHead::decode_exact(f3_bytes).unwrap(), foa_head_f3);

        // 4. Reject invalid OpusHead & dOps versions
        assert!(matches!(
            OpusHeadVersion::try_from_byte(0x10),
            Err(OpusCodecError::UnsupportedVersion(0x10))
        ));
        assert!(matches!(
            DopsVersion::try_from_byte(1),
            Err(OpusCodecError::UnsupportedVersion(1))
        ));

        // 5. OpusTags structured FIELD=VALUE & RFC 7845 §5.2.1 R128 Q7.8 gain tags
        let tags = OpusTags::new("yams/0.1.0")
            .try_with_comment("TITLE", "Live Opus Stream")
            .unwrap()
            .with_r128_track_gain(Q7_8Db::from_raw(-512))
            .with_r128_album_gain(Q7_8Db::from_raw(128));
        let tags_bytes = tags.encode_to_bytes().unwrap();
        assert_eq!(tags_bytes.len(), tags.encoded_len());
        let decoded_tags = OpusTags::decode_exact(tags_bytes).unwrap();
        assert_eq!(decoded_tags, tags);
        assert_eq!(decoded_tags.get("title"), Some("Live Opus Stream"));
        assert_eq!(
            decoded_tags.r128_track_gain().unwrap(),
            Some(Q7_8Db::from_raw(-512))
        );
        assert_eq!(
            decoded_tags.r128_album_gain().unwrap(),
            Some(Q7_8Db::from_raw(128))
        );
    }

    #[test]
    fn ogg_and_isobmff_share_mapping_codes_but_have_distinct_versions() {
        use wire_codec::{NodeStatus, ValueDomain, ValueStatus};

        // Two outputs, one mono stream. The second output is silent.
        let raw = *b"OpusHead\x01\x02\x38\x01\x80\xbb\0\0\0\0\xff\x01\0\0\xff";
        let ogg = OpusHead::inspect_slice(&raw);
        let mp4 = OpusSpecificBox::inspect_slice(&[
            0, 2, 1, 56, 0, 0, 0xbb, 0x80, 0, 0, 255, 1, 0, 0, 255,
        ]);
        assert_eq!(ogg.parsed.unwrap(), OpusHead::from(mp4.parsed.unwrap()));
        let version = ogg.tree.find_by_path("version").unwrap();
        assert_eq!(version.value_info().unwrap().label, "OpusHead v1");
        assert_eq!(
            mp4.tree
                .find_by_path("version")
                .unwrap()
                .desc
                .semantics
                .domain,
            Some(ValueDomain::Fixed)
        );

        let family = |tree: &wire_codec::SyntaxTree| {
            let node = tree.find_by_path("mapping_family").unwrap();
            assert_eq!(node.value_info().unwrap().label, "Discrete");
            for (index, expected) in [(0, "Decoded channel"), (1, "Silence")] {
                let entry = tree
                    .find_by_path(&format!("channel_mapping.mapping_entry[{index}]"))
                    .unwrap();
                assert_eq!(entry.value_info().unwrap().label, expected);
            }
            node.desc.semantics.values.unwrap()
        };
        let table = family(&ogg.tree);
        assert!(std::ptr::eq(table, family(&mp4.tree)));
        for (code, expected) in [
            (0, "Mono or stereo"),
            (1, "Vorbis surround"),
            (2, "Ambisonics"),
            (3, "Projection Ambisonics"),
            (4, "Reserved"),
            (239, "Reserved"),
            (240, "Experimental"),
            (254, "Experimental"),
            (255, "Discrete"),
        ] {
            assert_eq!(table.lookup(code).unwrap().label, expected);
        }
        assert!(table.lookup(256).is_none());

        let mut experimental = raw;
        experimental[18] = 254;
        let report = OpusHead::inspect_slice(&experimental);
        assert_eq!(
            report.parsed.unwrap().encode_to_bytes().unwrap().as_ref(),
            &experimental
        );
        let unknown = report.tree.find_by_path("mapping_family").unwrap();
        assert_eq!(unknown.value_info().unwrap().status, ValueStatus::Reserved);
        assert_eq!(
            report
                .tree
                .find_by_path("channel_mapping.raw_mapping")
                .unwrap()
                .desc
                .semantics
                .domain,
            Some(ValueDomain::Opaque)
        );

        let short = OpusHead::inspect_slice(&raw[..18]);
        assert!(short.parsed.is_err());
        let missing = short.tree.find_by_path("mapping_family").unwrap();
        assert_eq!(missing.status, NodeStatus::Truncated);
        assert!(missing.value_info().is_none());
    }

    #[test]
    fn opus_dops_packet_and_access_unit_semantics_cite_their_standards() {
        use crate::access_unit::OpusAccessUnit;
        use wire_codec::WireInspectWith;

        // dOps box: Opus-ISOBMFF 4.3.2 plus RFC 7845 / RFC 8486 cross-references.
        let dops = OpusSpecificBox::from(&OpusHead::stereo_48k(DEFAULT_OPUS_PRE_SKIP));
        let dops_report = OpusSpecificBox::inspect_bytes(dops.encode_to_bytes().unwrap());
        assert!(dops_report.parsed.is_ok());
        let ch_node = dops_report
            .tree
            .find_by_path("output_channel_count")
            .unwrap();
        assert_eq!(ch_node.desc.unit, Some("channels"));
        let ch_refs: Vec<_> = ch_node.semantics().refs().map(|r| r.citation()).collect();
        assert!(ch_refs.iter().any(|c| c == "Opus-ISOBMFF §4.3.2"));
        assert!(ch_refs.iter().any(|c| c == "RFC 7845 §5.1"));
        assert_eq!(
            dops_report
                .tree
                .find_by_path("output_gain")
                .unwrap()
                .desc
                .unit,
            Some("1/256 dB")
        );

        // Code 3 VBR padded packet with 2-byte length coding.
        let mut pkt_bytes = vec![0xe3, 0xc2, 2, 252, 0];
        pkt_bytes.resize(pkt_bytes.len() + 252 + 1 + 2, 0xaa);
        let pkt_report = OpusPacket::inspect_bytes(Bytes::from(pkt_bytes));
        assert!(pkt_report.parsed.is_ok());
        let count_node = pkt_report
            .tree
            .find_by_path("code3_header.frame_count")
            .unwrap();
        assert_eq!(count_node.desc.unit, Some("frames"));
        assert_eq!(
            count_node.semantics().refs().next().unwrap().citation(),
            "RFC 6716 §3.2.5"
        );
        let decoded_len = pkt_report
            .tree
            .find_by_path("code3_payload.frame_length_entry[0].frame_length_decoded")
            .unwrap();
        assert_eq!(decoded_len.desc.unit, Some("bytes"));
        assert_eq!(decoded_len.span.wire_bits(), 0);
        assert!(
            decoded_len
                .semantics()
                .field
                .semantics
                .note
                .unwrap()
                .contains("frame_length_b1")
        );
        let pad_refs: Vec<_> = pkt_report
            .tree
            .find_by_path("padding_len_indicator[0]")
            .unwrap()
            .semantics()
            .refs()
            .map(|r| r.citation())
            .collect();
        assert!(pad_refs.iter().any(|c| c == "RFC 6716 §3.2.5"));
        assert!(pad_refs.iter().any(|c| c == "RFC 8251 §4"));

        // Multistream access unit: RFC 7845 5.1.1 + RFC 6716 Appendix B.
        let au_bytes = Bytes::from_static(&[0xfc, 1, 0x11, 0xf8, 0x22]);
        let au_report = OpusAccessUnit::inspect_bytes_with(au_bytes, NonZeroU8::new(2).unwrap());
        assert!(au_report.parsed.is_ok());
        let stream_refs: Vec<_> = au_report
            .tree
            .find_by_path("streams.stream[0]")
            .unwrap()
            .semantics()
            .refs()
            .map(|r| r.citation())
            .collect();
        assert!(stream_refs.iter().any(|c| c == "RFC 6716 Appendix B"));
        assert!(stream_refs.iter().any(|c| c == "RFC 7845 §5.1.1"));
    }
}
