pub mod errors;
pub mod file;
pub mod header;
pub mod tag;

#[cfg(test)]
mod tests {
    use bytes::{Bytes, BytesMut};
    use wire_codec::{ByteWriter, WireDecode, WireEncode, WireInspect};

    use crate::{
        header::FLVHeader,
        tag::{
            FLVTag,
            flv_tag_body::{FLVTagBody, FLVTagBodyWithFilter},
            flv_tag_header::{FLVTagHeader, FLVTagType},
            video_tag_header::{
                AVCPacketType, CodecID, FrameTypeFLV, LegacyVideoTagHeader, VideoTagHeader,
            },
        },
    };

    #[test]
    fn tag_header_preserves_all_timestamp_bits_and_exposes_signed_time() {
        use wire_codec::{SyntaxValue, ValueDomain};
        let raw = [9, 0, 0, 0, 0xff, 0xff, 0xfe, 0xff, 0, 0, 0];
        let decoded = FLVTagHeader::decode_exact(&raw[..]).unwrap();
        assert_eq!(decoded.timestamp, 0xffff_fffe);
        assert_eq!(decoded.signed_timestamp_ms(), -2);
        assert_eq!(decoded.encode_to_vec().unwrap(), raw);
        let report = FLVTagHeader::inspect_slice(&raw);
        assert_eq!(report.parsed.unwrap().timestamp, decoded.timestamp);
        for (path, value, span) in [
            ("timestamp_low24", SyntaxValue::UInt(0xff_fffe), 4..7),
            ("timestamp_extended", SyntaxValue::UInt(0xff), 7..8),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.span.byte_range(), span);
            assert_eq!(node.value, value);
            assert_eq!(node.desc.semantics.domain, Some(ValueDomain::Numeric));
        }
        assert_eq!(
            report
                .tree
                .find_by_path("effective_timestamp_ms")
                .unwrap()
                .value,
            SyntaxValue::Int(-2)
        );
    }

    #[test]
    fn declared_tag_and_packet_codes_agree_with_typed_decoding() {
        use wire_codec::{InspectLabel, InspectValues};

        fn check<T: InspectLabel + InspectValues + TryFrom<u8>>() {
            for code in 0..=u8::MAX {
                let entry = T::TABLE.lookup(u64::from(code));
                match T::try_from(code) {
                    Ok(typed) => {
                        assert_eq!(entry, typed.value_info());
                        assert_eq!(entry.unwrap().label, typed.inspect_label().unwrap());
                    }
                    Err(_) => assert!(entry.is_none()),
                }
            }
        }
        check::<FLVTagType>();
        check::<AVCPacketType>();
        check::<crate::tag::audio_tag_header::SoundFormat>();
        check::<crate::tag::audio_tag_header::SoundRate>();
        check::<crate::tag::video_tag_header::FrameTypeFLV>();
        check::<crate::tag::video_tag_header::CodecID>();
        check::<crate::tag::video_tag_header::VideoCommand>();
        check::<crate::tag::enhanced::AvMultiTrackType>();
        check::<crate::tag::enhanced::ex_audio::ex_audio_header::AudioPacketType>();
        check::<crate::tag::enhanced::ex_audio::ex_audio_header::AudioPacketModExType>();
        check::<crate::tag::enhanced::ex_audio::ex_audio_body::AudioChannelOrder>();
        check::<crate::tag::enhanced::ex_audio::ex_audio_body::AudioChannel>();
        check::<crate::tag::enhanced::ex_video::ex_video_header::VideoPacketType>();
        check::<crate::tag::enhanced::ex_video::ex_video_header::VideoPacketModExType>();

        use crate::tag::enhanced::{
            ex_audio::ex_audio_header::{AudioFourCC, audio_four_cc_value},
            ex_video::ex_video_header::{VideoFourCC, video_four_cc_value},
        };
        for raw in [
            audio_four_cc_value::AC3_VALUE,
            audio_four_cc_value::EAC3_VALUE,
            audio_four_cc_value::OPUS_VALUE,
            audio_four_cc_value::MP3_VALUE,
            audio_four_cc_value::FLAC_VALUE,
            audio_four_cc_value::AAC_VALUE,
        ] {
            let typed = AudioFourCC::try_from(raw).unwrap();
            let entry = AudioFourCC::TABLE.lookup(u64::from(raw)).unwrap();
            assert_eq!(Some(entry), typed.value_info());
            assert_eq!(entry.label, typed.inspect_label().unwrap());
        }
        for raw in [
            video_four_cc_value::VP8_VALUE,
            video_four_cc_value::VP9_VALUE,
            video_four_cc_value::AV1_VALUE,
            video_four_cc_value::AVC_VALUE,
            video_four_cc_value::HEVC_VALUE,
        ] {
            let typed = VideoFourCC::try_from(raw).unwrap();
            let entry = VideoFourCC::TABLE.lookup(u64::from(raw)).unwrap();
            assert_eq!(Some(entry), typed.value_info());
            assert_eq!(entry.label, typed.inspect_label().unwrap());
        }
    }

    #[test]
    fn legacy_reserved_sound_formats_and_the_enhanced_sentinel_use_distinct_definitions() {
        use crate::tag::audio_tag_header::AudioTagHeader;
        use wire_codec::{SyntaxValue, ValueDomain, ValueStatus};

        for format in [7, 8, 14, 15] {
            let report = AudioTagHeader::inspect_slice(&[format << 4]);
            assert!(matches!(report.parsed, Ok(AudioTagHeader::Legacy(_))));
            let node = report.tree.find_by_path("flags.sound_format").unwrap();
            assert_eq!(node.value, SyntaxValue::UInt(format.into()));
            assert_eq!(node.value_info().unwrap().status, ValueStatus::Reserved);
        }
        let report = AudioTagHeader::inspect_slice(b"\x91Opus");
        assert!(matches!(report.parsed, Ok(AudioTagHeader::Enhanced(_))));
        let node = report
            .tree
            .find_by_path("enhanced.flags.sound_format")
            .unwrap();
        assert_eq!(node.value, SyntaxValue::UInt(9));
        assert_eq!(node.desc.semantics.domain, Some(ValueDomain::Fixed));
        assert!(
            node.semantics()
                .refs()
                .all(|r| r.spec == &media_standards::ENHANCED_RTMP_V2)
        );
    }

    #[test]
    fn audio_and_video_share_the_modifier_length_escape() {
        use crate::tag::audio_tag_header::AudioTagHeader;
        use wire_codec::{NodeStatus, SyntaxValue, ValueDomain, ValueKey};

        let audio = AudioTagHeader::inspect_slice(b"\x97\x02\0\0\x05\x01Opus");
        let video = VideoTagHeader::inspect_slice(b"\x97\xff\0\x02\0\0\x05\x03avc1");
        assert!(audio.parsed.is_ok() && video.parsed.is_ok());
        let path = "enhanced.mod_ex[0].mod_ex_data_size";
        let inline = audio.tree.find_by_path(path).unwrap();
        let escape = video.tree.find_by_path(path).unwrap();
        assert_eq!(inline.value, SyntaxValue::UInt(2));
        assert_eq!(inline.value_info().unwrap().key, ValueKey::Range(0, 254));
        assert_eq!(escape.value, SyntaxValue::UInt(255));
        assert_eq!(escape.value_info().unwrap().key, ValueKey::Exact(255));
        let table = inline.desc.semantics.values.unwrap();
        assert_eq!(escape.desc.semantics.values, Some(table));
        assert_eq!(table.lookup(254).unwrap().label, "Inline");
        assert_eq!(table.lookup(255).unwrap().label, "Extended");
        assert!(table.lookup(256).is_none());
        let extended = video
            .tree
            .find_by_path("enhanced.mod_ex[0].mod_ex_data_size_extended")
            .unwrap();
        assert_eq!(extended.value, SyntaxValue::UInt(2));
        assert_eq!(extended.desc.semantics.domain, Some(ValueDomain::Numeric));
        let short = AudioTagHeader::inspect_slice(b"\x97");
        assert!(short.parsed.is_err());
        let missing = short.tree.find_by_path(path).unwrap();
        assert_eq!(missing.status, NodeStatus::Truncated);
        assert!(missing.value_info().is_none());
    }

    #[test]
    fn flv_semantics_distinguish_flv10_1_filter_and_enhanced_v1_v2() {
        use wire_codec::{
            BitHit, BitPos, FieldRole, RefRole, SyntaxValue, ValueDomain, ValueKey, ValueStatus,
        };

        use crate::tag::{
            audio_tag_header::AudioTagHeader,
            enhanced::ex_audio::ex_audio_body::AudioMultichannelConfig,
            video_tag_header::VideoCommand,
        };

        // 1. Filtered FLV video tag with full-packet AES-CBC EncryptionFilterParams
        let mut enc_body = Vec::new();
        enc_body.push(1); // num_filters
        enc_body.extend_from_slice(b"\x02\x00\x0aEncryption"); // AMF0 string
        enc_body.extend_from_slice(&16u32.to_be_bytes()[1..]); // length = 16
        enc_body.extend_from_slice(&[0x11; 16]); // 16-byte IV
        enc_body.extend_from_slice(b"\x17\x01\x00\x00\x00\xaa\xbb"); // AVC NALU + payload
        let mut filtered_tag = vec![0x20 | u8::from(FLVTagType::Video)];
        filtered_tag.extend_from_slice(&(enc_body.len() as u32).to_be_bytes()[1..]);
        filtered_tag.extend_from_slice(&[0; 7]);
        filtered_tag.extend_from_slice(&enc_body);
        let report = FLVTag::inspect_slice(&filtered_tag);
        assert!(report.is_ok(), "{}", report.tree);
        let num_filters = report
            .tree
            .find_by_path("body_with_filter.body.filter.encryption_header.num_filters")
            .unwrap();
        assert_eq!(num_filters.span.byte_range(), 11..12);
        assert_eq!(num_filters.desc.semantics.domain, Some(ValueDomain::Fixed));
        assert_eq!(
            num_filters.semantics().refs().next().unwrap().citation(),
            "Adobe Flash Video Annex F.3.1"
        );
        let filter_name = report
            .tree
            .find_by_path("body_with_filter.body.filter.encryption_header.filter_name")
            .unwrap();
        assert_eq!(filter_name.role(), FieldRole::Computed);
        assert_eq!(filter_name.span.wire_bits(), 0);
        assert_eq!(filter_name.value, SyntaxValue::Text("Encryption".into()));
        assert_eq!(
            filter_name.value_info().unwrap().key,
            ValueKey::Text("Encryption")
        );
        assert_eq!(
            filter_name.semantics().refs().next().unwrap().citation(),
            "Adobe Flash Video Annex F.3.1"
        );
        let iv = report
            .tree
            .find_by_path("body_with_filter.body.filter.filter_params.iv")
            .unwrap();
        assert_eq!(iv.span.byte_range(), 28..44);
        assert_eq!(iv.desc.semantics.domain, Some(ValueDomain::Bytes));
        assert!(!iv.is_opaque());
        assert_eq!(
            report.tree.node_at_bit(BitPos::from_byte(28)),
            BitHit::Node(iv.id)
        );
        assert_eq!(
            iv.semantics().refs().next().unwrap().citation(),
            "Adobe Flash Video Annex F.3.2"
        );

        // 2. Selective Encryption ("SE") filter params with EncryptedAU = 1
        let mut se_body = Vec::new();
        se_body.push(1);
        se_body.extend_from_slice(b"\x02\x00\x02SE");
        se_body.extend_from_slice(&17u32.to_be_bytes()[1..]);
        se_body.push(0x80); // EncryptedAU = 1
        se_body.extend_from_slice(&[0x22; 16]);
        se_body.extend_from_slice(b"\xaf\x01\xde\xad");
        let mut se_tag = vec![0x20 | u8::from(FLVTagType::Audio)];
        se_tag.extend_from_slice(&(se_body.len() as u32).to_be_bytes()[1..]);
        se_tag.extend_from_slice(&[0; 7]);
        se_tag.extend_from_slice(&se_body);
        let se_report = FLVTag::inspect_slice(&se_tag);
        assert!(se_report.is_ok(), "{}", se_report.tree);
        let se_name = se_report
            .tree
            .find_by_path("body_with_filter.body.filter.encryption_header.filter_name")
            .unwrap();
        assert_eq!(se_name.value_info().unwrap().key, ValueKey::Text("SE"));
        let enc_au = se_report
            .tree
            .find_by_path("body_with_filter.body.filter.filter_params.flags.encrypted_au")
            .unwrap();
        assert_eq!(enc_au.span.start, BitPos::new(20, 0));
        assert_eq!(enc_au.span.end, BitPos::new(20, 1));
        assert_eq!(enc_au.value, SyntaxValue::Bool(true));
        assert_eq!(enc_au.desc.semantics.domain, Some(ValueDomain::Flag));
        let reserved = se_report
            .tree
            .find_by_path("filter_params.flags.reserved")
            .unwrap();
        assert_eq!(reserved.span.start, enc_au.span.end);
        assert_eq!(reserved.span.end, BitPos::new(21, 0));
        assert_eq!(reserved.value, SyntaxValue::UInt(0));
        assert_eq!(reserved.desc.semantics.domain, Some(ValueDomain::Reserved));
        let iv = se_report.tree.find_by_path("filter_params.iv").unwrap();
        assert_eq!(iv.span.byte_range(), 21..37);
        assert_eq!(se_report.parsed.unwrap().encode_to_vec().unwrap(), se_tag);
        assert_eq!(
            enc_au.semantics().refs().next().unwrap().citation(),
            "Adobe Flash Video Annex F.3.2"
        );

        // 3. Legacy non-standard CodecID (HEVC = 12) marked Private under FLV 10.1
        let legacy_hevc = VideoTagHeader::inspect_slice(&[0x1c, 0x01, 0x00, 0x00, 0x00]);
        assert!(legacy_hevc.is_ok(), "{}", legacy_hevc.tree);
        let frame = legacy_hevc.tree.find_by_path("flags.frame_type").unwrap();
        assert_eq!(frame.span.start, BitPos::new(0, 0));
        assert_eq!(frame.span.end, BitPos::new(0, 4));
        assert_eq!(frame.value_info().unwrap().label, "KeyFrame");
        assert!(
            frame
                .semantics()
                .refs()
                .all(|r| r.spec == &media_standards::FLV_10_1)
        );
        assert!(legacy_hevc.tree.find_by_path("enhanced").is_none());
        let codec_id = legacy_hevc.tree.find_by_path("flags.codec_id").unwrap();
        assert_eq!(codec_id.span.start, BitPos::new(0, 4));
        assert_eq!(codec_id.span.end, BitPos::new(1, 0));
        assert_eq!(codec_id.value_info().unwrap().status, ValueStatus::Private);
        assert_eq!(
            codec_id.semantics().refs().next().unwrap().citation(),
            "Adobe Flash Video Annex E.4.3.1"
        );

        // 4. Enhanced RTMP v2 Audio (ModEx + FourCC Opus) & MultichannelConfig cite V2 only
        let ex_audio = AudioTagHeader::inspect_slice(b"\x97\x02\x00\x01\x02\x01Opus");
        assert!(ex_audio.is_ok(), "{}", ex_audio.tree);
        let nano = ex_audio
            .tree
            .find_by_path("enhanced.mod_ex[0].timestamp_nano")
            .unwrap();
        assert_eq!(nano.span.byte_range(), 2..5);
        assert_eq!(nano.desc.unit, Some("ns"));
        let nano_specs: Vec<_> = nano.semantics().refs().map(|r| r.spec).collect();
        assert_eq!(nano_specs, vec![&media_standards::ENHANCED_RTMP_V2]);
        let audio_cc = ex_audio.tree.find_by_path("enhanced.four_cc").unwrap();
        assert_eq!(audio_cc.span.byte_range(), 6..10);
        assert_eq!(audio_cc.value_info().unwrap().label, "OPUS");
        assert!(
            audio_cc
                .semantics()
                .refs()
                .all(|r| r.spec == &media_standards::ENHANCED_RTMP_V2)
        );

        let mc = AudioMultichannelConfig::inspect_slice(&[2, 2, 0, 1]);
        assert!(mc.is_ok(), "{}", mc.tree);
        let order = mc.tree.find_by_path("channel_order").unwrap();
        assert_eq!(order.value_info().unwrap().label, "Custom");
        let orders = order.desc.semantics.values.unwrap();
        assert_eq!(orders.lookup(0).unwrap().status, ValueStatus::Unspecified);
        assert!(orders.lookup(3).is_none());
        let ch0 = mc.tree.find_by_path("channel[0].channel_mapping").unwrap();
        assert_eq!(ch0.span.byte_range(), 2..3);
        assert_eq!(ch0.value_info().unwrap().label, "FrontLeft");
        assert!(
            ch0.semantics()
                .refs()
                .all(|r| r.spec == &media_standards::ENHANCED_RTMP_V2)
        );

        // 5. Enhanced RTMP Video distinguishes v1+v2 fields from v2-only ModEx/Multitrack
        let ex_hevc = VideoTagHeader::inspect_slice(b"\x91hvc1\x00\x00\x21");
        assert!(ex_hevc.is_ok(), "{}", ex_hevc.tree);
        let hvc_cc = ex_hevc.tree.find_by_path("enhanced.four_cc").unwrap();
        assert_eq!(hvc_cc.role(), FieldRole::Stored);
        assert_eq!(hvc_cc.span.byte_range(), 1..5);
        assert_eq!(hvc_cc.value_info().unwrap().label, "HEVC");
        let hvc_specs: Vec<_> = hvc_cc.semantics().refs().map(|r| r.spec).collect();
        assert!(hvc_specs.contains(&&media_standards::ENHANCED_RTMP_V1));
        assert!(hvc_specs.contains(&&media_standards::ENHANCED_RTMP_V2));
        let cts = ex_hevc
            .tree
            .find_by_path("enhanced.composition_time")
            .unwrap();
        assert_eq!(cts.span.byte_range(), 5..8);
        assert_eq!(cts.role(), FieldRole::Stored);
        assert_eq!(cts.desc.unit, Some("ms"));
        let cts_specs: Vec<_> = cts.semantics().refs().map(|r| r.spec).collect();
        assert!(cts_specs.contains(&&media_standards::ENHANCED_RTMP_V1));
        assert!(cts_specs.contains(&&media_standards::ENHANCED_RTMP_V2));

        // ModEx + OneTrack: the original timestamp and both wrappers belong to V2.
        let ex_v2 = VideoTagHeader::inspect_slice(b"\x97\x02\x00\x00\x05\x06\x03avc1\x07");
        assert!(ex_v2.is_ok(), "{}", ex_v2.tree);
        for path in [
            "enhanced.flags.packet_type",
            "enhanced.mod_ex[0].timestamp_nano",
            "enhanced.mod_ex[0].flags.mod_ex_type",
            "enhanced.mod_ex[0].flags.packet_type",
            "enhanced.multitrack_flags.multi_track_type",
            "enhanced.four_cc",
            "enhanced.track_id",
        ] {
            let node = ex_v2
                .tree
                .find_by_path(path)
                .unwrap_or_else(|| panic!("{path}\n{}", ex_v2.tree));
            let semantics = node.semantics();
            let mut refs = semantics.refs().peekable();
            assert!(
                refs.peek().is_some() && refs.all(|r| r.spec == &media_standards::ENHANCED_RTMP_V2),
                "unexpected specs for {path}",
            );
        }
        let nano = ex_v2
            .tree
            .find_by_path("enhanced.mod_ex[0].timestamp_nano")
            .unwrap();
        assert_eq!(nano.span.byte_range(), 2..5);
        assert_eq!(nano.value, SyntaxValue::UInt(5));
        assert_eq!(nano.desc.unit, Some("ns"));
        assert_eq!(nano.role(), FieldRole::Stored);

        // A legacy command follows the packed FrameType and CodecID directly.
        let legacy_cmd = VideoTagHeader::inspect_slice(&[0x52, 0x01]);
        let VideoTagHeader::Legacy(header) = legacy_cmd.parsed.unwrap() else {
            panic!("expected a legacy video header");
        };
        assert_eq!(header.frame_type, FrameTypeFLV::CommandFrame);
        assert_eq!(header.video_command, Some(VideoCommand::EndSeek));
        let cmd = legacy_cmd.tree.find_by_path("video_command").unwrap();
        assert_eq!(cmd.span.byte_range(), 1..2);
        assert_eq!(cmd.value_info().unwrap().label, "EndSeek");

        // Enhanced CommandFrame cites V1, V2, and FLV 10.1 Annex E.4.3.1
        let ex_cmd = VideoTagHeader::inspect_slice(&[0xd0, 0x00]);
        assert!(ex_cmd.is_ok(), "{}", ex_cmd.tree);
        let cmd = ex_cmd.tree.find_by_path("enhanced.video_command").unwrap();
        assert_eq!(cmd.span.byte_range(), 1..2);
        assert_eq!(cmd.value_info().unwrap().label, "StartSeek");
        assert!(cmd.semantics().refs().any(|r| {
            r.spec == &media_standards::FLV_10_1
                && r.clause == Some("Annex E.4.3.1")
                && r.role == RefRole::Semantics
        }));

        // 6. ScriptData tag cites FLV 10.1 Annex E.4.4.1 and AMF 0 §2
        let mut script_wire = vec![u8::from(FLVTagType::Script), 0, 0, 5, 0, 0, 0, 0, 0, 0, 0];
        script_wire.extend_from_slice(b"\x02\x00\x02hi");
        let sr = FLVTag::inspect_slice(&script_wire);
        assert!(sr.is_ok(), "{}", sr.tree);
        let sd = sr
            .tree
            .find_by_path("body_with_filter.body.script_data")
            .unwrap();
        assert_eq!(sd.span.byte_range(), 11..16);
        assert!(!sr.tree.nodes.iter().any(|node| node.is_opaque()));
        assert_eq!(
            sd.semantics().refs().next().unwrap().citation(),
            "Adobe Flash Video Annex E.4.4.1"
        );
        let sv = sr
            .tree
            .find_by_path("body_with_filter.body.script_data.value[0]")
            .unwrap();
        assert_eq!(sv.span.byte_range(), 11..16);
        assert_eq!(sv.semantics().refs().next().unwrap().citation(), "AMF 0 §2");
    }

    #[test]
    fn aac_semantics_keep_the_original_code_even_when_the_decoder_normalizes_it() {
        use wire_codec::{InspectLabel, SyntaxValue};

        use crate::tag::audio_tag_header::{AACPacketType, AudioTagHeader};

        for code in 0..=u8::MAX {
            let raw = [0xaf, code];
            let report = AudioTagHeader::inspect_slice(&raw);
            let AudioTagHeader::Legacy(header) = report.parsed.unwrap() else {
                panic!("expected a legacy AAC packet")
            };
            let typed = header.aac_packet_type.unwrap();
            let node = report.tree.find_by_path("aac_packet_type").unwrap();
            assert_eq!(node.span.byte_range(), 1..2);
            assert_eq!(node.value, SyntaxValue::UInt(u64::from(code)));
            if code <= 1 {
                assert_eq!(node.value_info(), typed.value_info());
                assert_eq!(
                    node.value_info().unwrap().label,
                    typed.inspect_label().unwrap()
                );
            } else {
                // The legacy decoder folds every nonzero byte into AACRaw.
                assert_eq!(typed, AACPacketType::AACRaw);
                assert!(node.value_info().is_none());
                assert!(node.semantics().refs().next().is_some());
            }
        }
    }

    #[test]
    fn video_composition_time_is_signed_and_round_trips_all_three_bytes() {
        use wire_codec::SyntaxValue;

        for prefix in [b"\x27\x01".as_slice(), b"\xa1avc1", b"\xa1hvc1"] {
            for offset in [-8_388_608i32, -33, -1, 0, 42, 8_388_607] {
                let wire = [prefix, &offset.to_be_bytes()[1..]].concat();
                let report = VideoTagHeader::inspect_slice(&wire);
                let field = report
                    .tree
                    .nodes
                    .iter()
                    .find(|n| n.name() == "composition_time")
                    .unwrap();
                assert_eq!(field.value, SyntaxValue::Int(i64::from(offset)));
                assert_eq!(field.span.byte_range(), prefix.len()..wire.len());
                let plain = VideoTagHeader::decode_exact(wire.as_slice()).unwrap();
                for header in [report.parsed.unwrap(), plain] {
                    let (raw, encoded) = match header {
                        VideoTagHeader::Legacy(h) => {
                            (h.composition_time, h.encode_to_bytes().unwrap())
                        }
                        VideoTagHeader::Enhanced(h) => {
                            (h.tracks[&0].composition_time, h.encode_to_bytes().unwrap())
                        }
                    };
                    assert_eq!(raw, Some(offset));
                    assert_eq!(&encoded[..], &wire);
                }
            }
        }
    }

    #[test]
    fn test_flv_header_and_tag_single_pass_backpatching_and_zero_copy_framed() {
        let header = FLVHeader::new(true, true);
        let header_bytes = header.encode_to_bytes().unwrap();
        assert_eq!(header_bytes.len(), 9);
        let parsed_header = FLVHeader::decode_exact(header_bytes).unwrap();
        let _ = parsed_header;

        // Script tag with `data_size: 0` in header -> `FLVTag::encode` must backpatch exact 24-bit `data_size`!
        let script_tag = FLVTag {
            tag_header: FLVTagHeader {
                tag_type: FLVTagType::Script,
                data_size: 0,
                timestamp: 1234,
                filter_enabled: false,
            },
            body_with_filter: FLVTagBodyWithFilter {
                filter: None,
                body: FLVTagBody::Script {
                    value: vec![amf_formats::amf0::string("onMetaData")],
                },
            },
        };
        let encoded_script = script_tag.encode_to_bytes().unwrap();
        let hdr_report = FLVTagHeader::inspect_slice(&encoded_script[..FLVTagHeader::LEN]);
        assert!(hdr_report.is_ok(), "tree:\n{}", hdr_report.tree);
        let kind = hdr_report.tree.find_by_path("tag_flags.tag_type").unwrap();
        assert_eq!(kind.value_info().unwrap().label, "Script");
        assert_eq!(
            kind.semantics().refs().next().unwrap().citation(),
            "Adobe Flash Video Annex E.4.1"
        );
        assert_eq!(
            hdr_report
                .tree
                .find_by_path("effective_timestamp_ms")
                .unwrap()
                .value,
            wire_codec::SyntaxValue::Int(1234)
        );
        let decoded_script = FLVTag::decode_exact(encoded_script.clone()).unwrap();
        assert_eq!(decoded_script.tag_header.tag_type, FLVTagType::Script);
        assert_eq!(decoded_script.tag_header.timestamp, 1234);
        assert_eq!(
            decoded_script.tag_header.data_size as usize,
            encoded_script.len() - FLVTagHeader::LEN
        );

        // Video tag zero-copy `Bytes` slice check + byte-by-byte TCP `FLVTagFramed` roundtrip
        let video_tag = FLVTag {
            tag_header: FLVTagHeader {
                tag_type: FLVTagType::Video,
                data_size: 0,
                timestamp: 0x01_02_03_04,
                filter_enabled: false,
            },
            body_with_filter: FLVTagBodyWithFilter {
                filter: None,
                body: FLVTagBody::Video {
                    header: VideoTagHeader::Legacy(LegacyVideoTagHeader {
                        frame_type: FrameTypeFLV::KeyFrame,
                        codec_id: CodecID::AVC,
                        avc_packet_type: Some(AVCPacketType::NALU),
                        video_command: None,
                        composition_time: Some(33),
                    }),
                    body: Bytes::from_static(b"ZERO_COPY_AVCC_PAYLOAD"),
                },
            },
        };

        let mut wire = BytesMut::new();
        let framed = wire_codec::FramedWireCodec::<FLVTag>::new();
        framed.encode_frame(&script_tag, &mut wire).unwrap();
        framed.encode_frame(&video_tag, &mut wire).unwrap();

        // Verify zero-copy pointer identity on direct `decode_from_bytes`
        let video_wire = Bytes::copy_from_slice(&wire[encoded_script.len()..]);
        let expected_payload_ptr = unsafe { video_wire.as_ptr().add(FLVTagHeader::LEN + 5) };
        let direct_video = FLVTag::decode_exact(video_wire).unwrap();
        match direct_video.body_with_filter.body {
            FLVTagBody::Video { body, .. } => {
                assert_eq!(&body[..], b"ZERO_COPY_AVCC_PAYLOAD");
                assert_eq!(body.as_ptr(), expected_payload_ptr);
            }
            _ => panic!("expected video tag"),
        }

        // Byte-by-byte partial TCP stream decode
        let mut rx = BytesMut::new();
        let mut out = Vec::new();
        for b in wire.iter().copied() {
            ByteWriter::new(&mut rx).write_u8(b);
            if let Some(tag) = framed.decode_frame(&mut rx).unwrap() {
                out.push(tag);
            }
        }
        assert_eq!(out.len(), 2);
        assert!(rx.is_empty());
    }
}
