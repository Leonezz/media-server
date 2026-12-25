//! Pure Sans-I/O RIST (VSF TR-06-1 Simple / TR-06-2 Main GRE) protocol engine crate.

pub mod engine;
pub mod errors;
pub mod url;

pub use engine::{
    MP2T_PAYLOAD_TYPE, RistAction, RistNackMode, RistSessionConfig, RistSessionEngine,
};
pub use errors::{RistProtoError, RistProtoResult};
pub use url::{
    DEFAULT_RIST_BUFFER_MS, DEFAULT_RIST_VIRT_DST_PORT, RistProfile, RistRole, RistTargetUrl,
};

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use bytes::Bytes;
    use rist_formats::is_retransmitted_ssrc;
    use rtp_formats::packet::RtpTrivialPacket;
    use wire_codec::WireDecode;

    use super::*;

    #[test]
    fn rist_url_parses_profiles_and_fails_closed_on_encryption() {
        let simple =
            RistTargetUrl::parse("rist://127.0.0.1:5000/live/cam?buffer=150&cname=tx").unwrap();
        assert_eq!(simple.profile, RistProfile::Simple);
        assert_eq!(simple.role, RistRole::Caller);
        assert_eq!(simple.split_app_stream().unwrap(), ("live", "cam"));

        let main =
            RistTargetUrl::parse("rist://@127.0.0.1:1968?virt-dst-port=1968&buffer=300").unwrap();
        assert_eq!(main.profile, RistProfile::Main);
        assert_eq!(main.role, RistRole::Listener);

        assert!(matches!(
            RistTargetUrl::parse("rist://127.0.0.1:1968?aes-type=128"),
            Err(RistProtoError::UnsupportedEncryption)
        ));
        assert!(matches!(
            RistTargetUrl::parse("rist://127.0.0.1:1968?secret=mysecret"),
            Err(RistProtoError::UnsupportedEncryption)
        ));
    }

    #[test]
    fn main_gre_range_nack_and_ssrc_lsb_retransmit() {
        let t0 = Instant::now();
        let mut tx = RistSessionEngine::new(
            RistSessionConfig::new(RistProfile::Main, 0x1020_3040),
            100,
            t0,
        );
        let mut rx = RistSessionEngine::new(
            RistSessionConfig::new(RistProfile::Main, 0x5060_7080),
            100,
            t0,
        );

        let mut first_acts = tx
            .send_ts_payload(Bytes::from_static(b"ts0"), 9000, t0)
            .unwrap();
        assert_eq!(
            first_acts.len(),
            2,
            "expected initial RR+SDES heartbeat before first GRE RTP"
        );
        let _hb0 = match first_acts.remove(0) {
            RistAction::SendGre(b) => b,
            _ => panic!("expected heartbeat GRE"),
        };
        let g0 = match first_acts.remove(0) {
            RistAction::SendGre(b) => b,
            _ => panic!("expected GRE"),
        };
        let _g1_dropped = match tx
            .send_ts_payload(Bytes::from_static(b"ts1"), 10800, t0)
            .unwrap()
            .remove(0)
        {
            RistAction::SendGre(b) => b,
            _ => panic!("expected GRE"),
        };
        let g2 = match tx
            .send_ts_payload(Bytes::from_static(b"ts2"), 12600, t0)
            .unwrap()
            .remove(0)
        {
            RistAction::SendGre(b) => b,
            _ => panic!("expected GRE"),
        };

        let d0 = rx.on_gre_datagram(g0, t0).unwrap();
        assert!(matches!(d0.as_slice(), [RistAction::DeliverTs(b)] if &b[..] == b"ts0"));

        // Dropping #1 triggers Range NACK on #2 arrival.
        let nack_gre = rx
            .on_gre_datagram(g2, t0)
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                RistAction::SendGre(b) => Some(b),
                _ => None,
            })
            .expect("expected Range NACK GRE");

        let rex_gre = tx
            .on_gre_datagram(nack_gre, t0 + Duration::from_millis(5))
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                RistAction::SendGre(b) => Some(b),
                _ => None,
            })
            .expect("expected retransmitted GRE");

        // Confirm retransmitted RTP uses odd SSRC (LSB = 1).
        let gre = rist_formats::GrePacket::decode_exact(rex_gre.clone()).unwrap();
        let (_, _, inner_rtp) = gre.split_reduced_overhead().unwrap();
        let rtp = RtpTrivialPacket::decode_exact(inner_rtp).unwrap();
        assert!(is_retransmitted_ssrc(rtp.header.ssrc));

        // Delivering retransmission releases both ts1 and ts2 strictly in order.
        let delivered: Vec<Bytes> = rx
            .on_gre_datagram(rex_gre, t0 + Duration::from_millis(10))
            .unwrap()
            .into_iter()
            .filter_map(|a| match a {
                RistAction::DeliverTs(b) => Some(b),
                _ => None,
            })
            .collect();
        assert_eq!(
            delivered,
            vec![Bytes::from_static(b"ts1"), Bytes::from_static(b"ts2")]
        );
        assert_eq!(rx.repaired_packets, 1);
    }

    #[test]
    fn simple_profile_generic_nack_recovery() {
        let t0 = Instant::now();
        let mut tx = RistSessionEngine::new(
            RistSessionConfig::new(RistProfile::Simple, 0x2222_0000),
            10,
            t0,
        );
        let mut rx_cfg = RistSessionConfig::new(RistProfile::Simple, 0x3333_0000);
        rx_cfg.nack_mode = RistNackMode::GenericRtpfb;
        let mut rx = RistSessionEngine::new(rx_cfg, 10, t0);

        let mut first_acts = tx.send_ts_payload(Bytes::from_static(b"a"), 0, t0).unwrap();
        assert_eq!(
            first_acts.len(),
            2,
            "expected initial RR+SDES RTCP heartbeat before first RTP"
        );
        assert!(matches!(first_acts.remove(0), RistAction::SendRtcp(_)));
        let r0 = match first_acts.remove(0) {
            RistAction::SendRtp(b) => b,
            _ => panic!(),
        };
        let _r1 = tx.send_ts_payload(Bytes::from_static(b"b"), 1, t0).unwrap();
        let r2 = match tx
            .send_ts_payload(Bytes::from_static(b"c"), 2, t0)
            .unwrap()
            .remove(0)
        {
            RistAction::SendRtp(b) => b,
            _ => panic!(),
        };

        assert_eq!(rx.on_rtp_datagram(r0, t0).unwrap().len(), 1);
        let nack_rtcp = rx
            .on_rtp_datagram(r2, t0)
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                RistAction::SendRtcp(b) => Some(b),
                _ => None,
            })
            .expect("expected RTCP Generic NACK");
        let rex_rtp = tx
            .on_rtcp_datagram(nack_rtcp, t0 + Duration::from_millis(5))
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                RistAction::SendRtp(b) => Some(b),
                _ => None,
            })
            .expect("expected retransmitted RTP");
        let delivered: Vec<Bytes> = rx
            .on_rtp_datagram(rex_rtp, t0 + Duration::from_millis(10))
            .unwrap()
            .into_iter()
            .filter_map(|a| match a {
                RistAction::DeliverTs(b) => Some(b),
                _ => None,
            })
            .collect();
        assert_eq!(
            delivered,
            vec![Bytes::from_static(b"b"), Bytes::from_static(b"c")]
        );
    }

    #[test]
    fn compound_rr_plus_rist_app_triggers_retransmit() {
        use bytes::BytesMut;
        use rist_formats::{RistRangeNack, RistSeqRange, original_ssrc};
        use rtp_formats::rtcp::receiver_report::RtcpReceiverReport;
        use wire_codec::{ByteWriter, WireEncode};

        let t0 = Instant::now();
        let mut tx = RistSessionEngine::new(
            RistSessionConfig::new(RistProfile::Simple, 0x4444_0000),
            50,
            t0,
        );
        let _ = tx
            .send_ts_payload(Bytes::from_static(b"p50"), 0, t0)
            .unwrap();
        let _ = tx
            .send_ts_payload(Bytes::from_static(b"p51"), 1, t0)
            .unwrap();

        let mut buf = BytesMut::new();
        let mut w = ByteWriter::new(&mut buf);
        let mut rr = RtcpReceiverReport::default();
        rr.sender_ssrc = 0x9999_0000;
        rr.encode(&mut w).unwrap();
        RistRangeNack {
            sender_ssrc: 0x9999_0000,
            media_ssrc: original_ssrc(0x4444_0000),
            ranges: vec![RistSeqRange {
                start: 50,
                additional: 1,
            }],
        }
        .encode(&mut w)
        .unwrap();

        let acts = tx
            .on_rtcp_datagram(buf.freeze(), t0 + Duration::from_millis(5))
            .unwrap();
        assert_eq!(acts.len(), 2);
        assert_eq!(tx.rexmit_packets, 2);
    }
}
