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
pub use rtcp_app::{MAX_RIST_NACK_RANGES, RIST_APP_NAME, RTCP_PT_APP, RistRangeNack, RistSeqRange};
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
            has_checksum: true,
            has_key: true,
            has_seq: true,
            protocol_type: GRE_PROTO_KEEPALIVE,
            checksum: Some(0x1234),
            key: Some(0xDEAD_BEEF),
            sequence_number: Some(99),
            payload: Bytes::from_static(&[1, 2, 3, 4]),
        };
        let mut buf = BytesMut::new();
        pkt.encode(&mut ByteWriter::new(&mut buf)).unwrap();
        assert_eq!(GrePacket::decode_exact(buf.freeze()).unwrap(), pkt);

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
            has_checksum: false,
            has_key: false,
            has_seq: false,
            protocol_type: GRE_PROTO_VSF,
            checksum: None,
            key: None,
            sequence_number: None,
            payload: Bytes::from_static(&[
                0x00, 0x00, 0x00, 0x00, 0x13, 0x88, 0x07, 0xB0, 0x80, 0x21,
            ]),
        };
        assert!(!vsf_red.is_keepalive());
        let (src, dst, body) = vsf_red.split_reduced_overhead().unwrap();
        assert_eq!((src, dst), (5000, 1968));
        assert_eq!(body.as_ref(), &[0x80, 0x21]);

        let legacy_ka = GrePacket::keepalive(Bytes::from_static(DEFAULT_KEEPALIVE_BODY));
        assert_eq!(legacy_ka.protocol_type, 0x88B5);
        assert!(legacy_ka.is_keepalive());
        assert!(legacy_ka.split_reduced_overhead().is_none());

        let vsf_ka = GrePacket {
            has_checksum: false,
            has_key: false,
            has_seq: false,
            protocol_type: GRE_PROTO_VSF,
            checksum: None,
            key: None,
            sequence_number: None,
            payload: Bytes::from_static(&[0x00, 0x00, 0x80, 0x00, 0x02, 0x00]),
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
}
