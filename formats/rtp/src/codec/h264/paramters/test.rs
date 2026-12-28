#[cfg(test)]
mod tests {
    use crate::codec::h264::paramters::{
        packetization_mode::PacketizationMode, rfc6184::RtpH264Fmtp,
    };

    #[test]
    fn packetization_modes_are_literal_tokens_with_original_fmtp_spans() {
        use wire_codec::{
            BitHit, InspectLabel, InspectValues, RefOrigin, RefRole, TextInspect, ValueKey,
            ValueStatus,
        };

        for (token, mode) in [
            ("0", PacketizationMode::SingleNalu),
            ("1", PacketizationMode::NonInterleaved),
            ("2", PacketizationMode::Interleaved),
        ] {
            let prefix = "max-fs=102; packetization-mode= ";
            let interleaving = if mode == PacketizationMode::Interleaved {
                ";sprop-deint-buf-req=1024;sprop-interleaving-depth=1"
            } else {
                ""
            };
            let text = format!("{prefix}{token} {interleaving}");
            let parsed = text.parse::<RtpH264Fmtp>().unwrap();
            let report = RtpH264Fmtp::inspect_text(&text);
            assert_eq!(parsed.packetization_mode, Some(mode));
            assert_eq!(report.parsed.unwrap().packetization_mode, Some(mode));
            assert_eq!(mode.to_string(), token);
            assert_eq!(
                parsed.to_string(),
                format!("packetization-mode={token}{interleaving};max-fs=102")
            );

            let node = report.tree.find_by_path("packetization_mode").unwrap();
            assert_eq!(node.span.byte_range(), prefix.len()..prefix.len() + 1);
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
            let info = node.value_info().unwrap();
            assert_eq!(info.key, ValueKey::Text(token));
            assert_eq!(info.status, ValueStatus::Assigned);
            assert!(info.summary.is_some());
            assert_eq!(Some(info), mode.value_info());
            assert_eq!(Some(info), PacketizationMode::TABLE.lookup_text(token));
            assert!(
                node.semantics()
                    .sources()
                    .any(|(origin, source)| origin == RefOrigin::Table
                        && *source
                            == media_standards::RFC6184
                                .reference(RefRole::ValueTable, Some("8.1")))
            );
        }

        let absent = RtpH264Fmtp::inspect_text("max-fs=102");
        assert!(absent.parsed.unwrap().packetization_mode.is_none());
        assert!(absent.tree.find_by_path("packetization_mode").is_none());
        assert_eq!(PacketizationMode::default(), PacketizationMode::SingleNalu);
    }

    #[test]
    fn packetization_mode_rejects_empty_unknown_and_noncanonical_tokens() {
        use super::super::errors::H264SDPError;
        use wire_codec::{NodeStatus, TextInspect};
        for token in ["", "3", "01", "+1", "-1", "１"] {
            let text = format!("packetization-mode={token}");
            let report = RtpH264Fmtp::inspect_text(&text);
            for result in [text.parse::<RtpH264Fmtp>(), report.parsed] {
                assert!(matches!(
                    result,
                    Err(H264SDPError::InvalidPacketizationMode(_))
                ));
            }
            let node = report.tree.find_by_path("packetization_mode").unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(&text[node.span.byte_range()], token);
            assert!(node.value_info().is_none());
        }
    }

    #[test]
    fn extension_keeps_the_typed_parameter_set_failure_without_echoing_it() {
        use sdp_formats::attributes::fmtp::FormatParameters;
        use yams_diagnostics::{DiagnosticReport, find_source};

        let field = FormatParameters {
            fmt: 97,
            params: "sprop-parameter-sets=Z2QAHqzZQNg95vARAAADAAEAAAMAMA8WLZY=,PRIVATE_PARAM"
                .into(),
        };
        use wire_codec::{NodeStatus, TextInspect};
        let inspected = RtpH264Fmtp::inspect_text(&field.params);
        let first = inspected
            .tree
            .find_by_path("sprop_parameter_sets.parameter_set[0]")
            .unwrap();
        assert_eq!(inspected.tree.attachments_for(first.id).count(), 1);
        let bad = inspected
            .tree
            .find_by_path("sprop_parameter_sets.parameter_set[1]")
            .unwrap();
        assert_eq!(bad.status, NodeStatus::Invalid);
        assert_eq!(&field.params[bad.span.byte_range()], "PRIVATE_PARAM");
        assert_eq!(inspected.tree.diagnostics[0].node_id, bad.id);
        let err = RtpH264Fmtp::try_from(&field).unwrap_err();
        assert!(find_source::<base64::DecodeError>(&err).is_some());
        let report = DiagnosticReport::capture(&err);
        assert_eq!(report.code(), "h264.invalid_base64");
        let output = format!("{report} {err} {err:?}");
        for part in [
            "sdp.parse_extension",
            "h264.fmtp",
            "h264.decode_sprop",
            "index=1",
        ] {
            assert!(output.contains(part), "{output}");
        }
        assert!(!output.contains("PRIVATE_"));
        assert!(output.contains(&format!("byte_offset={}", bad.span.byte_range().start)));
    }

    #[test]
    fn sdp_extension_preserves_field_kind_and_the_second_token_offset() {
        use super::super::errors::{FmtpRangeError, H264SDPError};
        use sdp_formats::attributes::fmtp::FormatParameters;
        use yams_diagnostics::{DiagnosticReport, find_source};

        let field = FormatParameters {
            fmt: 99,
            params: "\u{2603}\u{2606}=PRIVATE_FIELD;max-fs=PRIVATE_FIELD".into(),
        };
        let error = RtpH264Fmtp::try_from(&field).unwrap_err();
        assert!(matches!(
            find_source::<H264SDPError>(&error),
            Some(H264SDPError::InvalidMaxFs(_))
        ));
        assert!(find_source::<std::num::ParseIntError>(&error).is_some());
        let report = DiagnosticReport::capture(&error);
        let text = report.to_string();
        assert_eq!(report.code(), "wire.invalid_integer");
        for part in ["pt=99", "field=max_fs", "h264.fmtp", "InvalidMaxFs"] {
            assert!(text.contains(part), "{text}");
        }
        assert!(text.contains(&format!(
            "byte_offset={}",
            field.params.rfind("PRIVATE").unwrap()
        )));
        assert!(!format!("{field:?} {text} {error:?}").contains("PRIVATE"));

        for key in [
            "in-band-parameter-sets",
            "level-asymmetry-allowed",
            "redundant-pic-cap",
            "use-level-src-parameter-sets",
        ] {
            for n in 0..=1 {
                let params = format!("{key}={n}");
                assert_eq!(params.parse::<RtpH264Fmtp>().unwrap().to_string(), params);
            }
            let err = format!("{key}=2").parse::<RtpH264Fmtp>().unwrap_err();
            assert!(matches!(
                find_source::<FmtpRangeError>(&err),
                Some(FmtpRangeError { value: 2, max: 1 })
            ));
            assert_eq!(DiagnosticReport::capture(&err).code(), "h264.fmtp_range");
        }
        let err = "profile-level-id=42zz01"
            .parse::<RtpH264Fmtp>()
            .unwrap_err();
        let token = find_source::<wire_codec::TextFieldError>(&err).unwrap();
        assert_eq!(
            (token.byte_offset, token.bytes),
            (Some("profile-level-id=42".len()), 2)
        );
        let parsed = "extension=PRIVATE_VALUE;max-fs=88"
            .parse::<RtpH264Fmtp>()
            .unwrap();
        assert!(parsed.to_string().contains("PRIVATE_VALUE"));
        assert!(!format!("{parsed:?}").contains("PRIVATE_VALUE"));
    }

    #[test]
    fn test_simple() {
        let parameters = "profile-level-id=42e016;max-mbps=108000;max-fs=3600";
        let parsed: RtpH264Fmtp = parameters.parse().unwrap();
        let bytes: [u8; 3] = parsed.profile_level_id.unwrap().into();
        assert_eq!(bytes, [0x42, 0xe0, 0x16]);
        assert_eq!(parsed.max_mbps, Some(108000));
        assert_eq!(parsed.max_fs, Some(3600));

        let serialized = parsed.to_string();
        assert_eq!(serialized, parameters);
    }

    #[test]
    fn test_simple2() {
        let parameters = "profile-level-id=42A01E; packetization-mode=2; sprop-parameter-sets=Z2QAHqzZQNg95vARAAADAAEAAAMAMA8WLZY=,aO+Pyw==; sprop-interleaving-depth=45; sprop-deint-buf-req=64000; sprop-init-buf-time=102478; deint-buf-cap=128000";
        let parsed: RtpH264Fmtp = parameters.parse().unwrap();
        let bytes: [u8; 3] = parsed.profile_level_id.unwrap().into();
        assert_eq!(bytes, [0x42, 0xa0, 0x1e]);
        assert_eq!(
            parsed.packetization_mode,
            Some(PacketizationMode::Interleaved)
        );
        assert_eq!(
            parsed.sprop_parameter_sets.unwrap().raw,
            vec![
                "Z2QAHqzZQNg95vARAAADAAEAAAMAMA8WLZY=".to_string(),
                "aO+Pyw==".to_string()
            ]
        );
        assert_eq!(parsed.sprop_interleaving_depth, Some(45));
        assert_eq!(parsed.sprop_deint_buf_req, Some(64000));
        assert_eq!(parsed.deint_buf_cap, Some(128000));
        assert_eq!(parsed.sprop_init_buf_time, Some(102478));
        assert_eq!(parsed.max_mbps, None);
    }

    #[test]
    fn a_failed_parameter_set_does_not_produce_partial_sdp() {
        use super::super::{builder::RtpH264FmtpBuilder, errors::H264SDPError};
        use yams_diagnostics::{DiagnosticReport, find_source};

        let field: RtpH264Fmtp =
            "sprop-parameter-sets=Z2QAHqzZQNg95vARAAADAAEAAAMAMA8WLZY=,aO+Pyw=="
                .parse()
                .unwrap();
        let mut field = field;
        field
            .sprop_parameter_sets
            .as_mut()
            .unwrap()
            .pps
            .first_mut()
            .unwrap()
            .weighted_bipred_idc = 4;
        let Err(seed_error) =
            crate::codec::h264::packet::sequencer::RtpH264Sequencer::try_from(&field)
        else {
            panic!("invalid initial PPS accepted");
        };
        assert!(matches!(seed_error, H264SDPError::EncodeParameterSet(_)));
        assert!(
            DiagnosticReport::capture(&seed_error)
                .to_string()
                .contains("h264.seed_sequencer")
        );
        let sets = field.sprop_parameter_sets.unwrap();
        let pps = sets.pps.into_iter().next().unwrap();
        let builder = RtpH264FmtpBuilder::new()
            .sps(sets.sps.into_iter().next().unwrap())
            .unwrap();
        let Err(error) = builder.pps(pps) else {
            panic!("invalid PPS accepted");
        };
        assert!(matches!(error, H264SDPError::EncodeParameterSet(_)));
        assert!(find_source::<codec_h264::errors::H264CodecError>(&error).is_some());
        let report = DiagnosticReport::capture(&error).to_string();
        for part in ["h264.encode_sprop", "kind=pps", "index=1"] {
            assert!(report.contains(part), "{report}");
        }
    }

    #[test]
    fn high_profile_avcc_checks_the_original_sps_bit_depth() {
        use codec_h264::avc_decoder_configuration_record::AvcDecoderConfigurationRecord;

        let mut fmtp: RtpH264Fmtp = "profile-level-id=64001e; sprop-parameter-sets=Z2QAHqzZQNg95vARAAADAAEAAAMAMA8WLZY=,aO+Pyw==".parse().unwrap();
        let record = AvcDecoderConfigurationRecord::try_from(&fmtp).unwrap();
        assert!(record.sps_ext_related.is_some());
        let sps = fmtp
            .sprop_parameter_sets
            .as_mut()
            .unwrap()
            .sps
            .first_mut()
            .unwrap();
        sps.profile_idc_related
            .as_mut()
            .unwrap()
            .bit_depth_chroma_minus8 = 256;
        assert!(AvcDecoderConfigurationRecord::try_from(&fmtp).is_err());
    }

    #[test]
    fn test_h264_fmtp_non_ascii_and_full_tree_inspection() {
        use wire_codec::{NodeStatus, TextInspect};

        // 6-byte non-ASCII input must return Err cleanly without UTF-8 boundary panic
        assert!("profile-level-id=€€".parse::<RtpH264Fmtp>().is_err());
        assert!("max-recv-level=€a".parse::<RtpH264Fmtp>().is_err());

        let parameters = "profile-level-id=42A01E; packetization-mode=2; sprop-parameter-sets=Z2QAHqzZQNg95vARAAADAAEAAAMAMA8WLZY=,aO+Pyw==; sprop-interleaving-depth=45; sprop-deint-buf-req=64000; max-mbps=108000";
        let report = RtpH264Fmtp::inspect_text(parameters);
        assert!(report.is_ok(), "tree:\n{}", report.tree);
        assert!(report.tree.find_by_path("sprop_parameter_sets").is_some());
        assert!(
            report
                .tree
                .find_by_path("sprop_interleaving_depth")
                .is_some()
        );
        assert!(report.tree.find_by_path("sprop_deint_buf_req").is_some());
        assert!(report.tree.find_by_path("max_mbps").is_some());

        let bad =
            RtpH264Fmtp::inspect_text("profile-level-id=42A01E; sprop-interleaving-depth=99999");
        assert!(bad.parsed.is_err());
        let bad_node = bad.tree.find_by_path("sprop_interleaving_depth").unwrap();
        assert_eq!(bad_node.status, NodeStatus::Invalid);
        assert_eq!(bad.tree.diagnostics[0].node_id, bad_node.id);
    }
}
