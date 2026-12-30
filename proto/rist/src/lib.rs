//! Pure Sans-I/O RIST (VSF TR-06-1 Simple / TR-06-2 Main GRE) protocol engine crate.

pub mod engine;
pub mod errors;
mod simple;
pub mod url;

pub use engine::{
    MP2T_PAYLOAD_TYPE, MainFirstPacket, RistAction, RistNackMode, RistSessionConfig,
    RistSessionEngine, rtp_timestamp_90khz,
};
pub use errors::{RistProtoError, RistProtoResult};
pub use simple::{
    SimpleRtcpRoutes, SimpleSenderReport, simple_receiver_media, valid_initial_simple_media,
};
pub use url::{
    DEFAULT_RIST_BUFFER_MS, DEFAULT_RIST_VIRT_DST_PORT, RistProfile, RistRole, RistTargetUrl,
    normalize_rist_url,
};

#[cfg(test)]
mod nack_tests;

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use bytes::Bytes;
    use rist_formats::is_retransmitted_ssrc;
    use rtp_formats::packet::RtpTrivialPacket;
    use wire_codec::WireDecode;

    use super::*;

    #[test]
    fn periodic_rtcp_uses_the_simple_profile_deadline_even_with_continuous_media() {
        let start = Instant::now();
        let tick = Duration::from_millis(100);
        for profile in [RistProfile::Simple, RistProfile::Main] {
            let mut tx =
                RistSessionEngine::new(RistSessionConfig::new(profile, 0x1234_0000), 12, start);
            let is_control = |actions: &[RistAction]| {
                let raw = match (profile, actions) {
                    (RistProfile::Simple, [RistAction::SendRtcp(raw)]) => raw.clone(),
                    (RistProfile::Main, [RistAction::SendGre(raw)]) => {
                        rist_formats::GrePacket::decode_exact(raw.clone())
                            .unwrap()
                            .split_reduced_overhead()
                            .unwrap()
                            .2
                    }
                    _ => panic!("expected one compound RTCP packet"),
                };
                rtp_formats::rtcp::compound_packet::RtcpCompoundPacket::decode_exact_with_mode(
                    raw,
                    rtp_formats::rtcp::compound_packet::RtcpValidationMode::Compound,
                )
                .unwrap();
            };
            let initial = tx
                .send_ts_payload(Bytes::from_static(b"ts"), 0, start)
                .unwrap();
            assert_eq!(initial.len(), 2);
            is_control(&initial[..1]);
            for cycle in 1..=4 {
                let due = start + tick * cycle;
                let before = due - Duration::from_millis(1);
                if cycle % 2 != 0 {
                    let sent = tx
                        .send_ts_payload(Bytes::from_static(b"ts"), 90, before)
                        .unwrap();
                    assert_eq!(sent.len(), 1);
                }
                assert_eq!(tx.next_deadline(before), due);
                assert!(tx.poll(before).unwrap().is_empty());
                is_control(&tx.poll(due).unwrap());
                assert!(tx.poll(due).unwrap().is_empty());
            }
        }
    }

    #[test]
    fn periodic_rtcp_counts_echo_replies_and_nacks_as_compound_reports() {
        let start = Instant::now();
        let tick = Duration::from_millis(100);
        let simple = |ssrc| {
            RistSessionEngine::new(RistSessionConfig::new(RistProfile::Simple, ssrc), 1, start)
        };
        let mut tx = simple(0x1234_0000);
        let mut rx = simple(0x5678_0000);
        let RistAction::SendRtcp(request) = tx.build_echo_challenge([6; 8]).unwrap() else {
            panic!("missing RTCP request");
        };
        let now = start + tick;
        let reply = rx.on_rtcp_datagram(request, now).unwrap();
        assert!(matches!(reply.as_slice(), [RistAction::SendRtcp(_)]));
        assert_eq!(rx.next_deadline(now), now + tick);
        assert!(rx.poll(now).unwrap().is_empty());

        // A gap detected at the periodic deadline already generates a complete
        // RR/SDES/NACK. Only the separate loss retry timer should remain due.
        let now = now + tick;
        for index in 0..=2 {
            let mut actions = tx
                .send_ts_payload(Bytes::from_static(b"ts"), 90 * index, now)
                .unwrap();
            let RistAction::SendRtp(raw) = actions.pop().unwrap() else {
                panic!("missing RTP");
            };
            if index != 1 {
                let actions = rx.on_rtp_datagram(raw, now).unwrap();
                if index == 2 {
                    assert!(matches!(actions.as_slice(), [RistAction::SendRtcp(_)]));
                }
            }
        }
        assert!(rx.poll(now).unwrap().is_empty());
        assert_eq!(rx.next_deadline(now), now + Duration::from_millis(25));
        let retried = rx.poll(now + tick).unwrap();
        assert!(matches!(retried.as_slice(), [RistAction::SendRtcp(_)]));
    }

    #[test]
    fn rist_url_parses_profiles_and_fails_closed_on_encryption() {
        assert_eq!(
            RistTargetUrl::parse("rist://[::1]:9000").unwrap().host,
            ::url::Host::<String>::Ipv6(std::net::Ipv6Addr::LOCALHOST)
        );
        let v6 = RistTargetUrl::parse("rist://@[::1]:1968?profile=1").unwrap();
        assert_eq!(
            v6.host,
            ::url::Host::<String>::Ipv6(std::net::Ipv6Addr::LOCALHOST)
        );
        assert_eq!(v6.role, RistRole::Listener);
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
    fn unknown_rist_versions_cannot_introduce_a_peer_or_change_media_state() {
        let start = Instant::now();
        let mut rx = RistSessionEngine::new(
            RistSessionConfig::new(RistProfile::Main, 0x1234_0000),
            1,
            start,
        );
        let deadline = rx.idle_deadline();
        let now = start + Duration::from_millis(20);
        let media = |flags| {
            Bytes::from(vec![
                0, flags, 0xcc, 0xe0, 0, 0, 0, 0, 0x13, 0x88, 7, 0xb0, 0x80, 33, 0, 1, 0, 0, 0, 1,
                0, 0, 0, 2, 0x47,
            ])
        };
        // An unknown outer-header format cannot be processed as a valid
        // tunnel containing an unsupported inner packet.
        for flags in [0x28, 0x30, 0x38] {
            assert_eq!(MainFirstPacket::classify(media(flags)), None);
            assert!(rx.on_gre_datagram(media(flags), now).is_err());
        }
        assert_eq!(rx.idle_deadline(), deadline);
        assert_eq!(rx.received_packets, 0);
        assert_eq!(rx.media_ssrc(), None);
        for flags in [0x18, 0x20] {
            assert_eq!(
                MainFirstPacket::classify(media(flags)),
                Some(MainFirstPacket::Media)
            );
        }
        rx.on_gre_datagram(media(0x20), now).unwrap();
        assert_eq!(rx.received_packets, 1);
        assert_eq!(rx.media_ssrc(), Some(2));
    }

    #[test]
    fn unsupported_gre_only_counts_as_activity_on_an_established_tunnel() {
        let start = Instant::now();
        let elapsed = Duration::from_millis(20);
        let now = start + elapsed;
        let mut rx = RistSessionEngine::new(
            RistSessionConfig::new(RistProfile::Main, 0x1234_0000),
            1,
            start,
        );
        let deadline = rx.idle_deadline();
        // This reserved VSF control carries the same ports and MP2T bytes
        // as a valid reduced-overhead packet.
        let mut raw = vec![
            0, 0x10, 0xcc, 0xe0, 0, 0, 0x80, 2, 0x13, 0x88, 7, 0xb0, 0x80, 33, 0, 1, 0, 0, 0, 1, 0,
            0, 0, 2, 0x47,
        ];
        let unsupported = Bytes::copy_from_slice(&raw);
        assert_eq!(MainFirstPacket::classify(unsupported.clone()), None);
        assert!(rx.on_gre_datagram(unsupported.slice(..7), now).is_err());
        assert_eq!(rx.idle_deadline(), deadline);
        assert!(rx.on_gre_datagram(unsupported, now).unwrap().is_empty());
        assert_eq!(rx.idle_deadline(), deadline + elapsed);
        assert_eq!(rx.received_packets, 0);
        assert_eq!(rx.media_ssrc(), None);

        raw[6..8].fill(0);
        let media = Bytes::from(raw);
        assert_eq!(
            MainFirstPacket::classify(media.clone()),
            Some(MainFirstPacket::Media)
        );
        rx.on_gre_datagram(media, now).unwrap();
        assert_eq!(rx.received_packets, 1);
        assert_eq!(rx.media_ssrc(), Some(2));
    }

    #[test]
    fn vsf_control_never_dispatches_an_inner_rtcp_request() {
        let now = Instant::now();
        let mut rx = RistSessionEngine::new(
            RistSessionConfig::new(RistProfile::Main, 0x1234_0000),
            1,
            now,
        );
        let RistAction::SendGre(request) = rx.build_echo_challenge([6; 8]).unwrap() else {
            panic!("missing GRE request");
        };
        assert_eq!(
            MainFirstPacket::classify(request.clone()),
            Some(MainFirstPacket::CompoundRtcp)
        );
        let mut raw = vec![0, 0x10, 0xcc, 0xe0, 0, 0, 0x80, 1];
        raw.extend_from_slice(&request[4..]);
        let control = Bytes::copy_from_slice(&raw);
        assert_eq!(MainFirstPacket::classify(control.clone()), None);
        assert!(rx.on_gre_datagram(control, now).unwrap().is_empty());

        raw[6..8].fill(0);
        let reduced = Bytes::from(raw);
        assert_eq!(
            MainFirstPacket::classify(reduced.clone()),
            Some(MainFirstPacket::CompoundRtcp)
        );
        let actions = rx.on_gre_datagram(reduced, now).unwrap();
        assert!(matches!(actions.as_slice(), [RistAction::SendGre(_)]));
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

        // Even a full packet of overlapping 65536-packet ranges must cap at 256 unique repairs.
        let mut huge = BytesMut::new();
        RistRangeNack {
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
        assert_eq!(rx.next_deadline(t0), t0 + Duration::from_millis(100));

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
        assert_eq!(app.ssrc, 0x1000_0000);
        assert_eq!(&app.payload[..], &[0xff, 0xfe, 0x00, 0x03]);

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

    #[test]
    fn echo_challenge_response_rejects_spoofs_and_requires_matching_ssrc_and_nonce() {
        use bytes::BytesMut;
        use rist_formats::{
            DEFAULT_KEEPALIVE_BODY, GrePacket, RIST_APP_NAME, RIST_APP_SUBTYPE_ECHO_REQUEST,
            RIST_APP_SUBTYPE_ECHO_RESPONSE,
        };
        use rtp_formats::{
            header::{PayloadType, RtpHeaderBuilder},
            rtcp::{
                app::RtcpAppPacket, common_header::RtcpCommonHeader,
                payload_types::RtcpPayloadType, receiver_report::RtcpReceiverReport,
                sdes::RtcpSourceDescriptionPacket,
            },
        };
        use wire_codec::{ByteWriter, WireEncode};

        let t0 = Instant::now();
        let nonce_a = [0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0];
        let nonce_b = [0xFE, 0xDC, 0xBA, 0x98, 0x76, 0x54, 0x32, 0x10];

        for profile in [RistProfile::Main, RistProfile::Simple] {
            let mut srv_a =
                RistSessionEngine::new(RistSessionConfig::new(profile, 0x1020_3040), 1, t0);
            let srv_b = RistSessionEngine::new(RistSessionConfig::new(profile, 0x5060_7080), 1, t0);
            let mut client =
                RistSessionEngine::new(RistSessionConfig::new(profile, 0x7080_90A0), 1, t0);

            let challenge_a = match srv_a.build_echo_challenge(nonce_a).unwrap() {
                RistAction::SendGre(b) if profile == RistProfile::Main => b,
                RistAction::SendRtcp(b) if profile == RistProfile::Simple => b,
                other => panic!("unexpected challenge action for {profile:?}: {other:?}"),
            };
            let challenge_b = match srv_b.build_echo_challenge(nonce_b).unwrap() {
                RistAction::SendGre(b) if profile == RistProfile::Main => b,
                RistAction::SendRtcp(b) if profile == RistProfile::Simple => b,
                other => panic!("unexpected challenge action for {profile:?}: {other:?}"),
            };

            // Reject echoed request (subtype=2 instead of subtype=3).
            assert!(!srv_a.confirm_echo_response(challenge_a.clone(), &nonce_a, t0));
            // Reject cross-server challenge and response (server B's ssrc + nonce).
            assert!(!srv_a.confirm_echo_response(challenge_b.clone(), &nonce_a, t0));
            let resp_b = match profile {
                RistProfile::Main => client.on_gre_datagram(challenge_b, t0).unwrap(),
                RistProfile::Simple => client.on_rtcp_datagram(challenge_b, t0).unwrap(),
            };
            let resp_b_bytes = match resp_b.into_iter().next().unwrap() {
                RistAction::SendGre(b) if profile == RistProfile::Main => b,
                RistAction::SendRtcp(b) if profile == RistProfile::Simple => b,
                other => panic!("unexpected response action: {other:?}"),
            };
            assert!(!srv_a.confirm_echo_response(resp_b_bytes, &nonce_a, t0));

            // Reject bare RR+SDES without ECHO_RESPONSE.
            let mut bare = BytesMut::new();
            let mut w = ByteWriter::new(&mut bare);
            let mut rr = RtcpReceiverReport::default();
            rr.sender_ssrc = 0x1020_3040;
            rr.encode(&mut w).unwrap();
            RtcpSourceDescriptionPacket::builder()
                .cname(0x1020_3040, "spoofer".to_owned())
                .unwrap()
                .build()
                .unwrap()
                .encode(&mut w)
                .unwrap();
            let bare_wire = match profile {
                RistProfile::Main => {
                    let mut g = BytesMut::new();
                    GrePacket::reduced_overhead(5001, 1969, &bare)
                        .encode(&mut ByteWriter::new(&mut g))
                        .unwrap();
                    g.freeze()
                }
                RistProfile::Simple => bare.freeze(),
            };
            assert!(!srv_a.confirm_echo_response(bare_wire, &nonce_a, t0));

            if profile == RistProfile::Main {
                // Reject GRE keepalive and RTP-in-GRE.
                let mut ka = BytesMut::new();
                GrePacket::keepalive(Bytes::from_static(DEFAULT_KEEPALIVE_BODY))
                    .encode(&mut ByteWriter::new(&mut ka))
                    .unwrap();
                assert!(!srv_a.confirm_echo_response(ka.freeze(), &nonce_a, t0));

                let rtp = RtpTrivialPacket::new(
                    RtpHeaderBuilder::new(PayloadType::try_from(MP2T_PAYLOAD_TYPE).unwrap())
                        .sequence_number(1)
                        .ssrc(0x1020_3040)
                        .build(),
                    Bytes::from_static(&[0x47; 188]),
                );
                let mut rtp_buf = BytesMut::new();
                rtp.encode(&mut ByteWriter::new(&mut rtp_buf)).unwrap();
                let mut gre_rtp = BytesMut::new();
                GrePacket::reduced_overhead(5000, 1968, &rtp_buf)
                    .encode(&mut ByteWriter::new(&mut gre_rtp))
                    .unwrap();
                assert!(!srv_a.confirm_echo_response(gre_rtp.freeze(), &nonce_a, t0));
            }

            // Valid matching nonce with wrong SSRC fails.
            let mut wrong_ssrc_buf = BytesMut::new();
            let mut w = ByteWriter::new(&mut wrong_ssrc_buf);
            let mut rr = RtcpReceiverReport::default();
            rr.sender_ssrc = 0x7080_90A0;
            rr.encode(&mut w).unwrap();
            RtcpSourceDescriptionPacket::builder()
                .cname(0x7080_90A0, "peer".to_owned())
                .unwrap()
                .build()
                .unwrap()
                .encode(&mut w)
                .unwrap();
            let mut payload = BytesMut::with_capacity(12);
            payload.extend_from_slice(&nonce_a);
            payload.extend_from_slice(&0u32.to_be_bytes());
            RtcpAppPacket {
                header: RtcpCommonHeader {
                    version: 2,
                    padding: false,
                    count: RIST_APP_SUBTYPE_ECHO_RESPONSE,
                    payload_type: RtcpPayloadType::App,
                    length: 5,
                },
                ssrc: 0xDEAD_BEE0,
                name: RIST_APP_NAME,
                payload: payload.freeze(),
            }
            .encode(&mut w)
            .unwrap();
            let wrong_ssrc_wire = match profile {
                RistProfile::Main => {
                    let mut g = BytesMut::new();
                    GrePacket::reduced_overhead(5001, 1969, &wrong_ssrc_buf)
                        .encode(&mut ByteWriter::new(&mut g))
                        .unwrap();
                    g.freeze()
                }
                RistProfile::Simple => wrong_ssrc_buf.freeze(),
            };
            assert!(!srv_a.confirm_echo_response(wrong_ssrc_wire, &nonce_a, t0));

            // Real client echoing challenge_a succeeds.
            let resp_a = match profile {
                RistProfile::Main => client.on_gre_datagram(challenge_a, t0).unwrap(),
                RistProfile::Simple => client.on_rtcp_datagram(challenge_a, t0).unwrap(),
            };
            assert_eq!(resp_a.len(), 1);
            let resp_a_bytes = match resp_a.into_iter().next().unwrap() {
                RistAction::SendGre(b) if profile == RistProfile::Main => b,
                RistAction::SendRtcp(b) if profile == RistProfile::Simple => b,
                other => panic!("unexpected response action: {other:?}"),
            };
            if profile == RistProfile::Main {
                let mut unknown = resp_a_bytes.to_vec();
                unknown[1] = 0x38; // RV=111 on an otherwise valid echo response.
                assert!(!srv_a.confirm_echo_response(Bytes::from(unknown), &nonce_a, t0));
            }
            assert!(srv_a.confirm_echo_response(resp_a_bytes, &nonce_a, t0));

            // Multiple ECHO_REQUESTs packed into one compound RTCP emit at most one response.
            let mut multi = BytesMut::new();
            let mut w = ByteWriter::new(&mut multi);
            let mut rr = RtcpReceiverReport::default();
            rr.sender_ssrc = 0x1020_3040;
            rr.encode(&mut w).unwrap();
            RtcpSourceDescriptionPacket::builder()
                .cname(0x1020_3040, "peer".to_owned())
                .unwrap()
                .build()
                .unwrap()
                .encode(&mut w)
                .unwrap();
            for n in [nonce_a, nonce_b] {
                let mut pl = BytesMut::with_capacity(12);
                pl.extend_from_slice(&n);
                pl.extend_from_slice(&0u32.to_be_bytes());
                RtcpAppPacket {
                    header: RtcpCommonHeader {
                        version: 2,
                        padding: false,
                        count: RIST_APP_SUBTYPE_ECHO_REQUEST,
                        payload_type: RtcpPayloadType::App,
                        length: 5,
                    },
                    ssrc: 0x1020_3040,
                    name: RIST_APP_NAME,
                    payload: pl.freeze(),
                }
                .encode(&mut w)
                .unwrap();
            }
            assert_eq!(
                client.on_rtcp_datagram(multi.freeze(), t0).unwrap().len(),
                1
            );
        }
    }
}
