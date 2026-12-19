#[cfg(test)]
mod tests {
    use crate::codec::h264::paramters::{
        packetization_mode::PacketizationMode, rfc6184::RtpH264Fmtp,
    };

    #[test]
    fn extension_keeps_the_typed_parameter_set_failure_without_echoing_it() {
        use sdp_formats::attributes::fmtp::FormatParameters;
        use yams_diagnostics::{DiagnosticReport, find_source};

        let field = FormatParameters {
            fmt: 97,
            params: "sprop-parameter-sets=Z2QAHqzZQNg95vARAAADAAEAAAMAMA8WLZY=,PRIVATE_PARAM"
                .into(),
        };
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
            .as_mut()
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

        let parameters = "profile-level-id=42A01E; packetization-mode=2; sprop-parameter-sets=Z2QAHqzZQNg95vARAAADAAEAAAMAMA8WLZY=,aO+Pyw==; sprop-interleaving-depth=45; max-mbps=108000";
        let report = RtpH264Fmtp::inspect_text(parameters);
        assert!(report.is_ok(), "tree:\n{}", report.tree);
        assert!(report.tree.find_by_path("sprop_parameter_sets").is_some());
        assert!(
            report
                .tree
                .find_by_path("sprop_interleaving_depth")
                .is_some()
        );
        assert!(report.tree.find_by_path("max_mbps").is_some());

        let bad =
            RtpH264Fmtp::inspect_text("profile-level-id=42A01E; sprop-interleaving-depth=99999");
        assert!(bad.parsed.is_err());
        let bad_node = bad.tree.find_by_path("sprop_interleaving_depth").unwrap();
        assert_eq!(bad_node.status, NodeStatus::Invalid);
        assert_eq!(bad.tree.diagnostics[0].node_id, bad_node.id);
    }
}
