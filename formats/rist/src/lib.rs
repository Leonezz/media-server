//! Pure Sans-I/O RIST (VSF TR-06-1 / TR-06-2) wire syntax and `WireInspect`.

pub mod errors;
pub mod gre;
pub mod rtcp_app;
pub mod ssrc;

pub use errors::{RistFormatError, RistFormatResult};
pub use gre::{
    DEFAULT_KEEPALIVE_BODY, GRE_PROTO_IPV4, GRE_PROTO_KEEPALIVE, GRE_PROTO_REDUCED_OVERHEAD,
    GRE_PROTO_VSF, GrePacket,
};
pub use rtcp_app::{
    MAX_RIST_NACK_RANGES, RIST_APP_NAME, RIST_APP_SUBTYPE_ECHO_REQUEST,
    RIST_APP_SUBTYPE_ECHO_RESPONSE, RIST_APP_SUBTYPE_RANGE_NACK, RIST_ECHO_PAYLOAD_LEN,
    RTCP_PT_APP, RistRangeNack, RistSeqRange,
};
pub use ssrc::{is_retransmitted_ssrc, original_ssrc, retransmit_ssrc};

#[cfg(test)]
mod tests {
    use bytes::{Bytes, BytesMut};
    use wire_codec::{ByteWriter, WireDecode, WireEncode, WireInspect};

    use super::*;

    #[test]
    fn gre_reduced_overhead_roundtrip_and_inspect() {
        let pkt = GrePacket::reduced_overhead(5000, 1968, &[0x80, 0x21, 0x00, 0x01]);
        let mut buf = BytesMut::new();
        pkt.encode(&mut ByteWriter::new(&mut buf)).unwrap();
        let bytes = buf.freeze();
        assert_eq!(GrePacket::decode_exact(bytes.clone()).unwrap(), pkt);
        let (src, dst, body) = pkt.split_reduced_overhead().unwrap();
        assert_eq!((src, dst), (5000, 1968));
        assert_eq!(&body[..], &[0x80, 0x21, 0x00, 0x01]);

        let report = GrePacket::inspect_bytes(bytes);
        assert_eq!(report.parsed.unwrap(), pkt);
        assert_eq!(
            report
                .tree
                .find_by_path("protocol_type")
                .unwrap()
                .span
                .byte_range(),
            2..4
        );
    }

    #[test]
    fn gre_optional_fields_and_invalid_version() {
        let pkt = GrePacket {
            protocol_type: GRE_PROTO_KEEPALIVE,
            checksum: Some(0x1234),
            key: Some(0xDEAD_BEEF),
            sequence_number: Some(99),
            vsf_type: None,
            vsf_subtype: None,
            src_port: None,
            dst_port: None,
            payload: Bytes::from_static(&[1, 2, 3, 4]),
        };
        let mut buf = BytesMut::new();
        pkt.encode(&mut ByteWriter::new(&mut buf)).unwrap();
        let bytes = buf.freeze();
        assert_eq!(bytes[0], 0xb0);
        assert_eq!(GrePacket::decode_exact(bytes.clone()).unwrap(), pkt);
        let report = GrePacket::inspect_bytes(bytes);
        assert_eq!(report.parsed.unwrap(), pkt);
        for name in ["has_checksum", "has_key", "has_seq"] {
            assert!(
                report
                    .tree
                    .find_by_path(&format!("flags_and_version.{name}"))
                    .is_some()
            );
        }

        let bad = Bytes::from_static(&[0x00, 0x01, 0x88, 0xB5]);
        assert!(matches!(
            GrePacket::decode_exact(bad),
            Err(RistFormatError::InvalidGre(_))
        ));
    }

    #[test]
    fn gre_vsf_keepalive_and_reduced_overhead_classification() {
        let legacy_red = GrePacket::reduced_overhead(5000, 1968, &[0x80, 0x21, 0x00, 0x01]);
        assert_eq!(legacy_red.protocol_type, 0x88B6);
        assert!(!legacy_red.is_keepalive());
        assert_eq!(
            legacy_red.split_reduced_overhead().unwrap().2.as_ref(),
            &[0x80, 0x21, 0x00, 0x01]
        );

        let vsf_red = GrePacket {
            protocol_type: GRE_PROTO_VSF,
            checksum: None,
            key: None,
            sequence_number: None,
            vsf_type: Some(0),
            vsf_subtype: Some(0),
            src_port: Some(5000),
            dst_port: Some(1968),
            payload: Bytes::from_static(&[0x80, 0x21]),
        };
        assert!(!vsf_red.is_keepalive());
        let (src, dst, body) = vsf_red.split_reduced_overhead().unwrap();
        assert_eq!((src, dst), (5000, 1968));
        assert_eq!(body.as_ref(), &[0x80, 0x21]);
        let mut vsf_buf = BytesMut::new();
        vsf_red.encode(&mut ByteWriter::new(&mut vsf_buf)).unwrap();
        let vsf_bytes = vsf_buf.freeze();
        let vsf_rep = GrePacket::inspect_bytes(vsf_bytes);
        assert_eq!(vsf_rep.parsed.unwrap(), vsf_red);
        assert_eq!(
            vsf_rep
                .tree
                .find_by_path("reduced_overhead.src_port")
                .unwrap()
                .span
                .byte_range(),
            8..10
        );
        assert_eq!(
            vsf_rep
                .tree
                .find_by_path("payload")
                .unwrap()
                .span
                .byte_range(),
            12..14
        );

        let legacy_ka = GrePacket::keepalive(Bytes::from_static(DEFAULT_KEEPALIVE_BODY));
        assert_eq!(legacy_ka.protocol_type, 0x88B5);
        assert!(legacy_ka.is_keepalive());
        assert!(legacy_ka.split_reduced_overhead().is_none());

        let vsf_ka = GrePacket {
            protocol_type: GRE_PROTO_VSF,
            checksum: None,
            key: None,
            sequence_number: None,
            vsf_type: Some(0),
            vsf_subtype: Some(0x8000),
            src_port: None,
            dst_port: None,
            payload: Bytes::from_static(&[0x02, 0x00]),
        };
        assert!(vsf_ka.is_keepalive());
        assert!(vsf_ka.split_reduced_overhead().is_none());
    }

    #[test]
    fn rist_range_nack_roundtrip_inspect_and_ssrc_lsb() {
        let nack = RistRangeNack {
            sender_ssrc: 0x1122_3344,
            media_ssrc: original_ssrc(0x5566_7789),
            ranges: vec![
                RistSeqRange {
                    start: 65535,
                    additional: 2,
                },
                RistSeqRange {
                    start: 100,
                    additional: 0,
                },
            ],
        };
        assert_eq!(
            nack.ranges[0].iter_seqs().collect::<Vec<_>>(),
            vec![65535, 0, 1]
        );
        assert!(!is_retransmitted_ssrc(nack.media_ssrc));
        assert!(is_retransmitted_ssrc(retransmit_ssrc(nack.media_ssrc)));

        let mut buf = BytesMut::new();
        nack.encode(&mut ByteWriter::new(&mut buf)).unwrap();
        let bytes = buf.freeze();
        assert_eq!(RistRangeNack::decode_exact(bytes.clone()).unwrap(), nack);

        let report = RistRangeNack::inspect_bytes(bytes);
        assert_eq!(report.parsed.unwrap(), nack);
        assert_eq!(
            report
                .tree
                .find_by_path("body.ranges[0].start")
                .unwrap()
                .span
                .byte_range(),
            16..18
        );
    }

    #[test]
    fn rist_range_nack_honors_rtcp_padding_and_gre_ports() {
        // V=2, P=1, subtype=0, PT=204, len_words=5 (20B body: 12B header fields + 4B range + 4B padding)
        let padded = Bytes::from_static(&[
            0xA0, 204, 0x00, 0x05, // common header + length_words = 5
            0x11, 0x22, 0x33, 0x44, // sender_ssrc
            b'R', b'I', b'S', b'T', // name
            0x55, 0x66, 0x77, 0x88, // media_ssrc
            0x00, 0x10, 0x00, 0x02, // range start=16, additional=2
            0x00, 0x00, 0x00, 0x04, // 4 bytes padding
        ]);
        let rep = RistRangeNack::inspect_bytes(padded);
        let parsed = rep.parsed.unwrap();
        assert_eq!(parsed.ranges.len(), 1);
        assert_eq!(parsed.ranges[0].start, 16);
        assert_eq!(parsed.ranges[0].additional, 2);
        assert_eq!(
            rep.tree
                .find_by_path("body.padding_bytes")
                .unwrap()
                .span
                .byte_range(),
            20..23
        );
        assert_eq!(
            rep.tree
                .find_by_path("body.padding_len")
                .unwrap()
                .span
                .byte_range(),
            23..24
        );

        // Invalid padding length (0 or > body) must be rejected.
        let bad_pad = Bytes::from_static(&[
            0xA0, 204, 0x00, 0x04, 0x11, 0x22, 0x33, 0x44, b'R', b'I', b'S', b'T', 0x55, 0x66,
            0x77, 0x88, 0x00, 0x00, 0x00, 0x00,
        ]);
        assert!(matches!(
            RistRangeNack::decode_exact(bad_pad),
            Err(RistFormatError::InvalidRtcpApp(_))
        ));

        // 0x88B6 reduced-overhead GRE records src_port/dst_port directly and payload starts at RTP.
        let gre = GrePacket::reduced_overhead(5000, 1968, &[0x80, 0x21, 0x00, 0x01]);
        let mut buf = BytesMut::new();
        gre.encode(&mut ByteWriter::new(&mut buf)).unwrap();
        let gre_rep = GrePacket::inspect_bytes(buf.freeze());
        assert_eq!(gre_rep.parsed.unwrap(), gre);
        assert_eq!(
            gre_rep
                .tree
                .find_by_path("reduced_overhead.src_port")
                .unwrap()
                .span
                .byte_range(),
            4..6
        );
        assert_eq!(
            gre_rep
                .tree
                .find_by_path("payload")
                .unwrap()
                .span
                .byte_range(),
            8..12
        );
    }
}
