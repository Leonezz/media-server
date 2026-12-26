/// Shared inbound and outbound limit for ICE-TCP records.
pub const ICE_TCP_MAX_FRAME_LEN: u16 = 16 * 1024;

pub mod dcep;
pub mod sctp;
pub mod sdp_extension;

#[cfg(test)]
mod sctp_dcep_tests {
    use bytes::Bytes;
    use wire_codec::{BitHit, BitPos, TextInspect, TextInspectWith, WireDecode, WireInspect};

    use super::{dcep::*, sctp::*, sdp_extension::rfc8841::*};
    use sdp_formats::session::Sdp;

    #[test]
    fn crc32c_matches_rfc9260_vector_and_sctp_inspect() {
        assert_eq!(wire_codec::crc::crc32c(&[b"123456789"]), 0xE306_9283);
        let pkt = SctpPacket {
            src_port: 5000,
            dst_port: 5000,
            verification_tag: 0x0102_0304,
            checksum: 0,
            chunks: vec![
                SctpChunk::InitAck(SctpInitChunk {
                    initiate_tag: 0xAABB_CCDD,
                    a_rwnd: 131_072,
                    num_outbound_streams: 16,
                    num_inbound_streams: 16,
                    initial_tsn: 42,
                    params: vec![
                        SctpInitParam::StateCookie(RedactedCookie(Bytes::from_static(b"SECRET"))),
                        SctpInitParam::ForwardTsnSupported,
                    ],
                }),
                SctpChunk::Data(SctpDataChunk {
                    unordered: false,
                    beginning: true,
                    ending: true,
                    tsn: 42,
                    stream_id: 0,
                    stream_seq: 0,
                    ppid: PPID_DCEP,
                    user_data: DcepMessage::Ack.encode_to_bytes().unwrap(),
                }),
            ],
        };
        let raw = pkt.encode_with_checksum().unwrap();
        assert!(SctpPacket::verify_checksum(&raw));
        let rep = SctpPacket::inspect_bytes(raw);
        assert!(rep.parsed.is_ok());
        assert!(!format!("{:?}", rep.tree).contains("SECRET"));
        let port = rep.tree.find_by_path("src_port").unwrap();
        assert_eq!(port.span.byte_range(), 0..2);
        assert_eq!(
            rep.tree.node_at_bit(BitPos::from_byte(0)),
            BitHit::Node(port.id)
        );
    }

    #[test]
    fn dcep_and_sdp_rfc8841_inspect_and_validation() {
        let open = DcepMessage::Open(DataChannelOpen {
            channel_type: DcepChannelType::PartialReliableTimed,
            priority: 256,
            reliability_parameter: 500,
            label: "meta".to_owned(),
            protocol: "json".to_owned(),
        });
        let raw = open.encode_to_bytes().unwrap();
        let rep = DcepMessage::inspect_bytes(raw);
        assert_eq!(rep.parsed.unwrap(), open);
        assert_eq!(
            rep.tree
                .find_by_path("open.label")
                .unwrap()
                .span
                .byte_range(),
            12..16
        );
        assert!(matches!(
            DcepMessage::decode_exact(Bytes::from_static(&[0x02, 0xFF])),
            Err(DcepError::UnexpectedAckPayload)
        ));

        let sdp = "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 0.0.0.0\r\na=sctp-port:5000\r\na=max-message-size:65536\r\n";
        let sdp_rep = Sdp::inspect_text_with(sdp, &WebRtcSdpInspector);
        assert!(sdp_rep.parsed.is_ok());
        assert!(SctpPort::parse_text("0").is_err());
        assert_eq!(MaxMessageSize::parse_text("0").unwrap().0, 0);
        assert!(MaxMessageSize::parse_text("abc").is_err());
    }
}
