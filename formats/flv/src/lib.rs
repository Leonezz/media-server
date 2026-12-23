pub mod errors;
pub mod header;
pub mod tag;

#[cfg(test)]
mod tests {
    use tokio_util::{
        bytes::{Bytes, BytesMut},
        codec::{Decoder, Encoder},
    };
    use wire_codec::{ByteWriter, WireDecode, WireEncode, WireInspect};

    use crate::{
        header::FLVHeader,
        tag::{
            FLVTag,
            flv_tag_body::{FLVTagBody, FLVTagBodyWithFilter},
            flv_tag_header::{FLVTagHeader, FLVTagType},
            framed::FLVTagFramed,
            video_tag_header::{
                AVCPacketType, CodecID, FrameTypeFLV, LegacyVideoTagHeader, VideoTagHeader,
            },
        },
    };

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
            wire_codec::SyntaxValue::UInt(1234)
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
        let mut framed = FLVTagFramed;
        framed.encode(script_tag, &mut wire).unwrap();
        framed.encode(video_tag, &mut wire).unwrap();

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
            if let Some(tag) = framed.decode(&mut rx).unwrap() {
                out.push(tag);
            }
        }
        assert_eq!(out.len(), 2);
        assert!(rx.is_empty());
    }
}
