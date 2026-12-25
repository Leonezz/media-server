//! Pure Sans-I/O RIST (VSF TR-06-1 Simple / TR-06-2 Main GRE) protocol engine crate.

pub mod engine;
pub mod errors;
pub mod url;

pub use engine::{
    MP2T_PAYLOAD_TYPE, RistAction, RistNackMode, RistSessionConfig, RistSessionEngine,
    rtp_timestamp_90khz,
};
pub use errors::{RistProtoError, RistProtoResult};
pub use url::{
    DEFAULT_RIST_BUFFER_MS, DEFAULT_RIST_VIRT_DST_PORT, RistProfile, RistRole, RistTargetUrl,
    normalize_rist_url,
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

    #[test]
    fn rtcp_nack_ssrc_filter_bounded_oom_guard_pt_check_and_wrap_merge() {
        use bytes::BytesMut;
        use rist_formats::{MAX_RIST_NACK_RANGES, RistRangeNack, RistSeqRange, original_ssrc};
        use rtp_formats::header::{PayloadType, RtpHeaderBuilder};
        use wire_codec::{ByteWriter, WireEncode};

        let t0 = Instant::now();
        let mut tx = RistSessionEngine::new(
            RistSessionConfig::new(RistProfile::Simple, 0x2222_0000),
            0,
            t0,
        );
        for i in 0..300u16 {
            let _ = tx
                .send_ts_payload(Bytes::from_static(b"pkt"), u32::from(i) * 1800, t0)
                .unwrap();
        }

        // Mismatched media_ssrc must retransmit 0 packets.
        let mut bad_ssrc = BytesMut::new();
        RistRangeNack {
            sender_ssrc: 0x9999_0000,
            media_ssrc: 0xDEAD_BEE0,
            ranges: vec![RistSeqRange {
                start: 0,
                additional: 10,
            }],
        }
        .encode(&mut ByteWriter::new(&mut bad_ssrc))
        .unwrap();
        assert!(
            tx.on_rtcp_datagram(bad_ssrc.freeze(), t0)
                .unwrap()
                .is_empty()
        );

        // Huge overlapping ranges (256 * 65536 = 16M seqs if materialized!) must cap at 256 unique.
        let mut huge = BytesMut::new();
        RistRangeNack {
            sender_ssrc: 0x9999_0000,
            media_ssrc: original_ssrc(0x2222_0000),
            ranges: vec![
                RistSeqRange {
                    start: 0,
                    additional: u16::MAX,
                };
                MAX_RIST_NACK_RANGES
            ],
        }
        .encode(&mut ByteWriter::new(&mut huge))
        .unwrap();
        let acts = tx.on_rtcp_datagram(huge.freeze(), t0).unwrap();
        assert_eq!(acts.len(), 256);
        assert_eq!(tx.rexmit_packets, 256);

        // Non-MP2T payload type is rejected.
        let mut rx = RistSessionEngine::new(
            RistSessionConfig::new(RistProfile::Simple, 0x3333_0000),
            0,
            t0,
        );
        let bad_pt_pkt = RtpTrivialPacket::new(
            RtpHeaderBuilder::new(PayloadType::try_from(96).unwrap())
                .sequence_number(1)
                .ssrc(0x1000_0000)
                .build(),
            Bytes::from_static(b"x"),
        );
        let mut rbuf = BytesMut::new();
        bad_pt_pkt.encode(&mut ByteWriter::new(&mut rbuf)).unwrap();
        assert!(rx.on_rtp_datagram(rbuf.freeze(), t0).is_err());

        // Idle next_deadline skips 25ms NACK timer when no gaps exist.
        assert!(rx.next_deadline(t0) >= t0 + Duration::from_millis(200));

        // Wraparound across 65535 -> 0 merges into one contiguous Range NACK.
        let mut rx_wrap = RistSessionEngine::new(
            RistSessionConfig::new(RistProfile::Simple, 0x3333_0000),
            65533,
            t0,
        );
        let make_rtp = |seq: u16, ssrc: u32| -> Bytes {
            let p = RtpTrivialPacket::new(
                RtpHeaderBuilder::new(PayloadType::try_from(MP2T_PAYLOAD_TYPE).unwrap())
                    .sequence_number(seq)
                    .ssrc(ssrc)
                    .build(),
                Bytes::from_static(b"ts"),
            );
            let mut b = BytesMut::new();
            p.encode(&mut ByteWriter::new(&mut b)).unwrap();
            b.freeze()
        };
        let _ = rx_wrap
            .on_rtp_datagram(make_rtp(65533, 0x1000_0000), t0)
            .unwrap();
        let wrap_acts = rx_wrap
            .on_rtp_datagram(make_rtp(2, 0x1000_0000), t0)
            .unwrap();
        let nack_raw = wrap_acts
            .into_iter()
            .find_map(|a| match a {
                RistAction::SendRtcp(b) => Some(b),
                _ => None,
            })
            .expect("expected wraparound Range NACK");
        // Verify merged range is start=65534, additional=3 (covering 65534, 65535, 0, 1).
        let compound =
            rtp_formats::rtcp::compound_packet::RtcpCompoundPacket::decode_exact_with_mode(
                nack_raw,
                rtp_formats::rtcp::compound_packet::RtcpValidationMode::ReducedSize,
            )
            .unwrap();
        let app = compound
            .packets()
            .iter()
            .find_map(|p| match p {
                rtp_formats::rtcp::RtcpPacket::App(a) => Some(a),
                _ => None,
            })
            .expect("expected APP packet");
        assert_eq!(app.payload.len(), 8); // 4B media_ssrc + 1x 4B range
        assert_eq!(u16::from_be_bytes([app.payload[4], app.payload[5]]), 65534);
        assert_eq!(u16::from_be_bytes([app.payload[6], app.payload[7]]), 3);

        // SSRC switch resets loss detector & sequencer cleanly.
        let ssrc2_acts = rx_wrap
            .on_rtp_datagram(make_rtp(10, 0x2000_0000), t0)
            .unwrap();
        assert!(
            ssrc2_acts
                .iter()
                .any(|a| matches!(a, RistAction::DeliverTs(_)))
        );

        // rtp_timestamp_90khz uses exact i128 conversion without overflow.
        assert_eq!(rtp_timestamp_90khz(1_000_000_000, 100), 90_100);
        assert_eq!(
            rtp_timestamp_90khz(-1_000_000_000, 100),
            100u32.wrapping_sub(90_000)
        );

        // Unsupported multi-link weight parameter rejected explicitly.
        assert!(RistTargetUrl::parse("rist://127.0.0.1:1968?weight=5").is_err());
    }

    #[test]
    fn duplicate_nacks_enforce_per_sequence_cooldown_and_max_count() {
        use bytes::BytesMut;
        use rist_formats::{RistRangeNack, RistSeqRange, original_ssrc};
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
        let mut nack_buf = BytesMut::new();
        RistRangeNack {
            sender_ssrc: 0x9999_0000,
            media_ssrc: original_ssrc(0x4444_0000),
            ranges: vec![RistSeqRange {
                start: 50,
                additional: 0,
            }],
        }
        .encode(&mut ByteWriter::new(&mut nack_buf))
        .unwrap();
        let nack = nack_buf.freeze();

        // Blasting 10 duplicate NACKs within cooldown emits only 1 retransmission.
        let mut sent = 0usize;
        for ms in 0..10u64 {
            sent += tx
                .on_rtcp_datagram(nack.clone(), t0 + Duration::from_millis(ms))
                .unwrap()
                .len();
        }
        assert_eq!(sent, 1);

        // After cooldown windows, allowed up to MAX_REXMIT_PER_SEQ (4 total), then capped.
        for step in 1..=6u64 {
            let at = t0 + Duration::from_millis(step * 30);
            let _ = tx.on_rtcp_datagram(nack.clone(), at).unwrap();
        }
        assert_eq!(tx.rexmit_packets, 4);

        // Even far later, capped seq stays suppressed until sequence wrap overwrites it.
        assert!(
            tx.on_rtcp_datagram(nack, t0 + Duration::from_secs(10))
                .unwrap()
                .is_empty()
        );
    }
}
