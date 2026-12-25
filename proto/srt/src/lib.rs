//! Pure Sans-I/O SRT v1.5 protocol engine crate.

pub mod crypto;
pub mod engine;
pub mod errors;
pub mod send_buffer;
pub mod syn_cookie;
pub mod tsbpd;
pub mod url;

pub use crypto::{
    HaicryptContext, Passphrase, aes_kw_unwrap, aes_kw_wrap, csprng_initial_seq, csprng_socket_id,
    derive_kek,
};
pub use engine::{
    SRT_DEFAULT_FC, SRT_DEFAULT_MTU, SRT_MAX_LIVE_PAYLOAD, SRT_VERSION_1_5_0, SrtAction,
    SrtEstablishedInfo, SrtSessionConfig, SrtSessionEngine, SrtState,
};
pub use errors::{SrtProtoError, SrtProtoResult};
pub use send_buffer::{BufferedPacket, SendBuffer};
pub use syn_cookie::SynCookieGenerator;
pub use tsbpd::{TsbpdReceiver, compact_nak_entries};
pub use url::{
    DEFAULT_SRT_LATENCY_MS, DEFAULT_SRT_TIMEOUT_MS, SrtMode, SrtTargetUrl, normalize_srt_url,
};

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::time::{Duration, Instant};

    use bytes::Bytes;
    use srt_formats::{KmCipher, KmKeyLen, SeqNumber, SrtControlCif, SrtPacket, SrtRejectReason};

    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn rfc3394_aes_key_wrap_vectors() {
        // RFC 3394 §4.1: 128-bit KEK, 128-bit Key Data
        let kek128 = hex("000102030405060708090A0B0C0D0E0F");
        let kd128 = hex("00112233445566778899AABBCCDDEEFF");
        let wrapped128 = aes_kw_wrap(&kek128, &kd128).unwrap();
        assert_eq!(
            wrapped128,
            hex("1FA68B0A8112B447AEF34BD8FB5A7B829D3E862371D2CFE5")
        );
        assert_eq!(aes_kw_unwrap(&kek128, &wrapped128).unwrap(), kd128);

        // RFC 3394 §4.6: 256-bit KEK, 256-bit Key Data
        let kek256 = hex("000102030405060708090A0B0C0D0E0F101112131415161718191A1B1C1D1E1F");
        let kd256 = hex("00112233445566778899AABBCCDDEEFF000102030405060708090A0B0C0D0E0F");
        let wrapped256 = aes_kw_wrap(&kek256, &kd256).unwrap();
        assert_eq!(
            wrapped256,
            hex("28C9F404C4B810F4CBCCB35CFB87F8263F5786E2D80ED326CBC7F0E71A99F43BFB988B9B7A02DD21")
        );
        assert_eq!(aes_kw_unwrap(&kek256, &wrapped256).unwrap(), kd256);

        // Wrong KEK yields BadSecret.
        let mut wrong = kek128.clone();
        wrong[0] ^= 0xFF;
        assert!(matches!(
            aes_kw_unwrap(&wrong, &wrapped128),
            Err(SrtProtoError::BadSecret)
        ));
    }

    #[test]
    fn syn_cookie_verifies_current_and_previous_bucket() {
        let g = SynCookieGenerator::from_secret(&[0x42; 32]);
        let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        let c = g.generate(peer, 1000);
        assert!(g.verify(peer, c, 1000));
        assert!(g.verify(peer, c, 1060));
        assert!(!g.verify(peer, c, 1200));
        let other: SocketAddr = "127.0.0.1:12346".parse().unwrap();
        assert!(!g.verify(other, c, 1000));
    }

    #[test]
    fn handshake_encryption_arq_and_badsecret_rejection() {
        let t0 = Instant::now();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let pass = Passphrase::try_new("super-secret-pass").unwrap();

        let mut caller_cfg = SrtSessionConfig::caller(101, ip, ip);
        caller_cfg.passphrase = Some(pass.clone());
        caller_cfg.key_len = KmKeyLen::Aes256;
        caller_cfg.cipher = KmCipher::AesCtr;
        caller_cfg.stream_id = Some("#!::r=live/test,m=publish".to_owned());
        let mut caller = SrtSessionEngine::new(caller_cfg, SeqNumber::new(1000).unwrap(), t0);

        let mut listener_cfg = SrtSessionConfig::listener(202, ip, ip);
        listener_cfg.passphrase = Some(pass);
        let mut listener = SrtSessionEngine::new(listener_cfg, SeqNumber::new(500).unwrap(), t0);

        // Induction
        let c_acts = caller.start(t0).unwrap();
        let SrtAction::SendPacket(ind_req) = c_acts.into_iter().next().unwrap() else {
            panic!("expected induction");
        };
        let SrtPacket::Control(ind_ctrl) = ind_req else {
            panic!("expected control");
        };
        let SrtControlCif::Handshake(ind_cif) = ind_ctrl.cif else {
            panic!("expected hs");
        };
        let ind_rsp = SrtSessionEngine::build_induction_response(
            ip,
            202,
            0x1234_5678,
            ind_cif.srt_socket_id,
            ind_cif.initial_packet_seq,
            0,
        );

        // Conclusion
        let c_acts = caller.on_packet(ind_rsp, t0).unwrap();
        let SrtAction::SendPacket(concl_req) = c_acts.into_iter().next().unwrap() else {
            panic!("expected conclusion");
        };
        let SrtPacket::Control(c_ctrl) = concl_req else {
            panic!("expected control");
        };
        let SrtControlCif::Handshake(c_cif) = c_ctrl.cif else {
            panic!("expected hs");
        };
        let l_acts = listener.accept_conclusion(&c_cif, t0).unwrap();
        assert_eq!(
            listener.remote_stream_id(),
            Some("#!::r=live/test,m=publish")
        );
        let concl_rsp = l_acts
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .unwrap();
        let c_est = caller.on_packet(concl_rsp, t0).unwrap();
        assert!(c_est.iter().any(|a| matches!(a, SrtAction::Established(_))));
        assert!(caller.is_encrypted() && listener.is_encrypted());

        // Send 3 packets, drop packet #2 to trigger NAK + rexmit + in-order TSBPD delivery.
        let p0 = caller
            .send_payload(Bytes::from_static(b"pkt0"), t0)
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .unwrap();
        let p1 = caller
            .send_payload(Bytes::from_static(b"pkt1"), t0 + Duration::from_millis(10))
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .unwrap();
        let p2 = caller
            .send_payload(Bytes::from_static(b"pkt2"), t0 + Duration::from_millis(20))
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .unwrap();

        let _ = listener.on_packet(p0, t0).unwrap();
        // Deliver p2 before p1 -> listener emits NAK for seq 1001.
        let acts_p2 = listener
            .on_packet(p2, t0 + Duration::from_millis(20))
            .unwrap();
        let nak = acts_p2
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .expect("expected immediate NAK");
        let rexmits = caller
            .on_packet(nak, t0 + Duration::from_millis(22))
            .unwrap();
        let rexmit_p1 = rexmits
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .expect("expected rexmit for pkt1");
        assert!(matches!(rexmit_p1, SrtPacket::Data(ref d) if d.header.retransmitted));
        let _ = p1;
        let _ = listener
            .on_packet(rexmit_p1, t0 + Duration::from_millis(25))
            .unwrap();

        // Advance past TSBPD latency -> all 3 delivered strictly in order.
        let delivered: Vec<Bytes> = listener
            .poll(t0 + Duration::from_millis(200))
            .unwrap()
            .into_iter()
            .filter_map(|a| match a {
                SrtAction::DeliverPayload(b) => Some(b),
                _ => None,
            })
            .collect();
        assert_eq!(
            delivered,
            vec![
                Bytes::from_static(b"pkt0"),
                Bytes::from_static(b"pkt1"),
                Bytes::from_static(b"pkt2"),
            ]
        );

        // Wrong passphrase -> BadSecret rejection.
        let mut wrong_cfg = SrtSessionConfig::listener(303, ip, ip);
        wrong_cfg.passphrase = Some(Passphrase::try_new("wrong-passphrase-123").unwrap());
        let mut wrong_listener = SrtSessionEngine::new(wrong_cfg, SeqNumber::new(1).unwrap(), t0);
        assert_eq!(
            wrong_listener.accept_conclusion(&c_cif, t0).unwrap_err(),
            SrtRejectReason::BadSecret
        );
    }

    #[test]
    fn srt_url_parser_validates_and_redacts() {
        let u = SrtTargetUrl::parse(
            "srt://127.0.0.1:9000?mode=caller&streamid=#!::r=live/cam,m=publish&passphrase=TOP_SECRET_123&pbkeylen=32&latency=200",
        )
        .unwrap();
        assert_eq!(u.mode, SrtMode::Caller);
        assert_eq!(u.key_len, KmKeyLen::Aes256);
        assert_eq!(u.latency_ms, 200);
        let dbg = format!("{u:?}");
        assert!(!dbg.contains("TOP_SECRET_123"));
        assert!(!dbg.contains("live/cam"));

        assert!(SrtTargetUrl::parse("srt://127.0.0.1:9000?passphrase=short").is_err());
        assert!(SrtTargetUrl::parse("srt://127.0.0.1:9000?transtype=file").is_err());
        assert!(SrtTargetUrl::parse("srt://127.0.0.1:9000?bogus=1").is_err());
        assert!(
            SrtTargetUrl::parse("srt://127.0.0.1:9000?latency=100&rcvlatency=120").is_err(),
            "conflicting latency aliases must fail"
        );
        assert!(
            SrtTargetUrl::parse("srt://127.0.0.1:9000?timeout=1000&connect_timeout=2000").is_err(),
            "conflicting timeout aliases must fail"
        );
        let multi_hash = SrtTargetUrl::parse(
            "srt://127.0.0.1:9000?mode=caller&streamid=#!::r=live/a#b,m=publish&latency=100",
        )
        .unwrap();
        assert_eq!(
            multi_hash.stream_id.as_deref(),
            Some("#!::r=live/a#b,m=publish")
        );
    }

    #[test]
    fn tsbpd_dropreq_tombstones_byte_budget_and_ts_wrap_never_livelock() {
        let t0 = Instant::now();
        let mut r = TsbpdReceiver::new(
            32,
            Duration::from_millis(50),
            true,
            SeqNumber::new(100).unwrap(),
        );

        // Receive 100 and 103 (gap 101..=102).
        r.insert(
            SeqNumber::new(100).unwrap(),
            0xFFFF_FE00,
            Bytes::from_static(b"a"),
            t0,
        )
        .unwrap();
        assert!(
            !r.insert(
                SeqNumber::new(103).unwrap(),
                0x0000_0200,
                Bytes::from_static(b"d"),
                t0 + Duration::from_millis(1)
            )
            .unwrap()
            .is_empty()
        );
        // Out-of-order pre-wrap timestamp must not underflow.
        r.insert(
            SeqNumber::new(101).unwrap(),
            0xFFFF_FF00,
            Bytes::from_static(b"b"),
            t0 + Duration::from_millis(2),
        )
        .unwrap();
        // DROPREQ with start_off > 0 creates tombstone for seq 102.
        r.apply_drop_req(SeqNumber::new(102).unwrap(), SeqNumber::new(102).unwrap());
        assert_eq!(r.next_ack_seq(), SeqNumber::new(104).unwrap());
        let out = r.poll_deliver(t0 + Duration::from_millis(200));
        assert_eq!(
            out.into_iter().collect::<Vec<_>>(),
            vec![
                Bytes::from_static(b"a"),
                Bytes::from_static(b"b"),
                Bytes::from_static(b"d"),
            ]
        );
        assert_eq!(r.next_deliver_seq(), SeqNumber::new(104).unwrap());

        // DROPREQ with end_off > capacity advances next_deliver_seq cleanly.
        r.apply_drop_req(SeqNumber::new(104).unwrap(), SeqNumber::new(250).unwrap());
        assert_eq!(r.next_deliver_seq(), SeqNumber::new(251).unwrap());

        // Hard cap future timestamp jump (e.g. +1 hour jump delivers within 2*latency + 500ms).
        r.insert(
            SeqNumber::new(251).unwrap(),
            0x0000_0200u32.wrapping_add(3_600_000_000),
            Bytes::from_static(b"z"),
            t0 + Duration::from_millis(200),
        )
        .unwrap();
        let deadline = r.next_delivery_deadline().unwrap();
        assert!(deadline <= t0 + Duration::from_millis(200 + 100 + 500));

        // tlpktdrop = false returns BufferFull on burst >= capacity instead of silent livelock.
        let mut strict = TsbpdReceiver::new(
            32,
            Duration::from_millis(50),
            false,
            SeqNumber::new(0).unwrap(),
        );
        strict
            .insert(
                SeqNumber::new(0).unwrap(),
                0,
                Bytes::from_static(b"init"),
                t0,
            )
            .unwrap();
        assert!(matches!(
            strict.insert(SeqNumber::new(40).unwrap(), 0, Bytes::from_static(b"x"), t0),
            Err(SrtProtoError::BufferFull { .. })
        ));

        // Byte budget evicts oldest buffered packet when tlpktdrop = true.
        let mut byte_capped = TsbpdReceiver::new(
            32,
            Duration::from_millis(50),
            true,
            SeqNumber::new(0).unwrap(),
        )
        .with_max_buffered_bytes(10);
        byte_capped
            .insert(
                SeqNumber::new(0).unwrap(),
                0,
                Bytes::from_static(b"123456"),
                t0,
            )
            .unwrap();
        byte_capped
            .insert(
                SeqNumber::new(1).unwrap(),
                1000,
                Bytes::from_static(b"abcdef"),
                t0,
            )
            .unwrap();
        assert!(byte_capped.buffered_bytes() <= 10);
        assert_eq!(byte_capped.next_deliver_seq(), SeqNumber::new(1).unwrap());
        assert_eq!(byte_capped.dropped_too_late, 1);
    }

    #[test]
    fn caller_rejects_missing_kmrsp_when_encryption_configured() {
        let t0 = Instant::now();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let pass = Passphrase::try_new("super-secret-pass").unwrap();
        let mut caller_cfg = SrtSessionConfig::caller(101, ip, ip);
        caller_cfg.passphrase = Some(pass);
        let mut caller = SrtSessionEngine::new(caller_cfg, SeqNumber::new(10).unwrap(), t0);

        let _ = caller.start(t0).unwrap();
        let ind_rsp = SrtSessionEngine::build_induction_response(ip, 202, 0x1111, 101, 10, 0);
        let _ = caller.on_packet(ind_rsp, t0).unwrap();

        // Rogue listener omits KMRSP completely.
        let rogue_concl = SrtPacket::Control(srt_formats::SrtControlPacket {
            header: srt_formats::ControlPacketHeader {
                control_type: srt_formats::ControlType::Handshake,
                subtype: 0,
                type_specific_info: 0,
                timestamp_us: 0,
                dst_socket_id: 101,
            },
            cif: SrtControlCif::Handshake(Box::new(srt_formats::HandshakeCif {
                version: 5,
                encryption_field: 0,
                extension_field: srt_formats::hs_ext_flags::HSREQ,
                initial_packet_seq: 10,
                max_transmission_unit: 1500,
                max_flow_window_size: 8192,
                handshake_type: srt_formats::HandshakeType::Conclusion,
                srt_socket_id: 202,
                syn_cookie: 0x1111,
                peer_ip_raw: srt_formats::encode_hs_peer_ip(ip),
                extensions: vec![srt_formats::HsExtension::HsRsp(
                    srt_formats::HsV5Capabilities {
                        srt_version: SRT_VERSION_1_5_0,
                        srt_flags: srt_formats::srt_flags::DEFAULT_LIVE,
                        recv_tsbpd_delay_ms: 120,
                        send_tsbpd_delay_ms: 120,
                    },
                )],
            })),
        });
        assert!(matches!(
            caller.on_packet(rogue_concl, t0),
            Err(SrtProtoError::Unsecure)
        ));
        assert_eq!(caller.state(), SrtState::Closed);
        assert!(!caller.is_encrypted());
    }

    #[test]
    fn aes_gcm_aad_preserves_kk_runtime_km_refresh_and_send_precheck() {
        let t0 = Instant::now();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let pass = Passphrase::try_new("super-secret-pass").unwrap();
        let mut c_cfg = SrtSessionConfig::caller(111, ip, ip);
        c_cfg.passphrase = Some(pass.clone());
        c_cfg.cipher = KmCipher::AesGcm;
        c_cfg.key_len = KmKeyLen::Aes128;
        let mut caller = SrtSessionEngine::new(c_cfg, SeqNumber::new(1).unwrap(), t0);

        let mut l_cfg = SrtSessionConfig::listener(222, ip, ip);
        l_cfg.passphrase = Some(pass);
        l_cfg.cipher = KmCipher::AesGcm;
        l_cfg.key_len = KmKeyLen::Aes128;
        let mut listener = SrtSessionEngine::new(l_cfg, SeqNumber::new(1).unwrap(), t0);

        let _ = caller.start(t0).unwrap();
        let ind = SrtSessionEngine::build_induction_response(ip, 222, 0x2222, 111, 1, 0);
        let SrtAction::SendPacket(SrtPacket::Control(ctrl)) =
            caller.on_packet(ind, t0).unwrap().remove(0)
        else {
            panic!("expected conclusion");
        };
        let SrtControlCif::Handshake(hs) = ctrl.cif else {
            panic!("expected hs");
        };
        let l_rsp = listener
            .accept_conclusion(&hs, t0)
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .unwrap();
        let _ = caller.on_packet(l_rsp, t0).unwrap();

        // Oversized payload fails without advancing seq or msg_num.
        let seq_before = caller.next_send_seq();
        let msg_before = caller.next_msg_num();
        assert!(matches!(
            caller.send_payload(Bytes::from(vec![0u8; SRT_MAX_LIVE_PAYLOAD + 1]), t0),
            Err(SrtProtoError::PayloadTooLarge { .. })
        ));
        assert_eq!(caller.next_send_seq(), seq_before);
        assert_eq!(caller.next_msg_num(), msg_before);

        // Encrypt on Even slot (pkt0), then rotate to Odd via KMREQ and encrypt pkt1.
        let pkt0 = caller
            .send_payload(Bytes::from_static(b"even-msg"), t0)
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .unwrap();
        let km_req = caller
            .initiate_key_refresh(t0)
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .unwrap();
        let km_rsp = listener
            .on_packet(km_req, t0)
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .unwrap();
        assert!(matches!(
            km_rsp,
            SrtPacket::Control(ref c)
                if matches!(c.cif, SrtControlCif::KmRsp(srt_formats::KmPayload::Message(_)))
        ));
        caller.on_packet(km_rsp, t0).unwrap();

        let pkt1 = caller
            .send_payload(
                Bytes::from_static(b"odd-msg"),
                t0 + Duration::from_millis(5),
            )
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .unwrap();

        // Both in-flight Even pkt0 (marked retransmitted=true) AND new Odd pkt1 decrypt cleanly!
        let mut pkt0_rex = pkt0.clone();
        if let SrtPacket::Data(ref mut d) = pkt0_rex {
            d.header.retransmitted = true;
        }
        // Flipping KK bits fails AES-GCM AAD verification.
        let mut pkt0_bad_kk = pkt0.clone();
        if let SrtPacket::Data(ref mut d) = pkt0_bad_kk {
            d.header.encryption = srt_formats::KeySpec::Odd;
        }
        assert!(listener.on_packet(pkt0_bad_kk, t0).is_err());

        listener.on_packet(pkt0_rex, t0).unwrap();
        listener
            .on_packet(pkt1, t0 + Duration::from_millis(5))
            .unwrap();
        let delivered: Vec<Bytes> = listener
            .poll(t0 + Duration::from_millis(200))
            .unwrap()
            .into_iter()
            .filter_map(|a| match a {
                SrtAction::DeliverPayload(b) => Some(b),
                _ => None,
            })
            .collect();
        assert_eq!(
            delivered,
            vec![
                Bytes::from_static(b"even-msg"),
                Bytes::from_static(b"odd-msg")
            ]
        );
    }

    #[test]
    fn rendezvous_three_step_handshake_and_same_socket_id_rejection() {
        let t0 = Instant::now();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let mut a_cfg = SrtSessionConfig::caller(500, ip, ip);
        a_cfg.mode = SrtMode::Rendezvous;
        let mut b_cfg = SrtSessionConfig::caller(400, ip, ip);
        b_cfg.mode = SrtMode::Rendezvous;
        let mut a = SrtSessionEngine::new(a_cfg, SeqNumber::new(1).unwrap(), t0);
        let mut b = SrtSessionEngine::new(b_cfg, SeqNumber::new(1).unwrap(), t0);

        let SrtAction::SendPacket(wa) = a.start(t0).unwrap().remove(0) else {
            panic!("expected WaveAHand from A");
        };
        let SrtAction::SendPacket(wb) = b.start(t0).unwrap().remove(0) else {
            panic!("expected WaveAHand from B");
        };

        // Responder B waits for Initiator A's Conclusion.
        assert!(b.on_packet(wa, t0).unwrap().is_empty());
        assert_eq!(b.state(), SrtState::WaveAHandSent);

        // Initiator A sends Conclusion(HSREQ).
        let SrtAction::SendPacket(concl_req) = a.on_packet(wb, t0).unwrap().remove(0) else {
            panic!("expected Conclusion from Initiator A");
        };
        // Even if Responder never saw WaveAHand, early Conclusion in WaveAHandSent works!
        let SrtAction::SendPacket(concl_rsp) = b.on_packet(concl_req, t0).unwrap().remove(0) else {
            panic!("expected Conclusion response from Responder B");
        };
        let a_acts = a.on_packet(concl_rsp, t0).unwrap();
        let agreement = a_acts
            .iter()
            .find_map(|act| match act {
                SrtAction::SendPacket(p) => Some(p.clone()),
                _ => None,
            })
            .expect("expected Agreement from Initiator A");
        assert_eq!(a.state(), SrtState::Connected);
        let b_acts = b.on_packet(agreement, t0).unwrap();
        assert!(
            b_acts
                .iter()
                .any(|x| matches!(x, SrtAction::Established(_)))
        );
        assert_eq!(b.state(), SrtState::Connected);

        // Equal socket ID rejected with RdvCookie.
        let mut c_cfg = SrtSessionConfig::caller(500, ip, ip);
        c_cfg.mode = SrtMode::Rendezvous;
        let mut d_cfg = SrtSessionConfig::caller(500, ip, ip);
        d_cfg.mode = SrtMode::Rendezvous;
        let mut c = SrtSessionEngine::new(c_cfg, SeqNumber::new(1).unwrap(), t0);
        let mut d = SrtSessionEngine::new(d_cfg, SeqNumber::new(1).unwrap(), t0);
        let SrtAction::SendPacket(wc) = c.start(t0).unwrap().remove(0) else {
            panic!("expected WaveAHand");
        };
        let _ = d.start(t0).unwrap();
        let acts = d.on_packet(wc, t0).unwrap();
        assert!(
            acts.iter()
                .any(|x| matches!(x, SrtAction::Closed(Some(SrtRejectReason::RdvCookie))))
        );
        assert_eq!(d.state(), SrtState::Closed);
    }

    #[test]
    fn srt_idle_deadline_and_rtt_ackack_and_dst_filter() {
        let t0 = Instant::now();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let mut c = SrtSessionEngine::new(
            SrtSessionConfig::caller(10, ip, ip),
            SeqNumber::new(1).unwrap(),
            t0,
        );
        let mut l = SrtSessionEngine::new(
            SrtSessionConfig::listener(20, ip, ip),
            SeqNumber::new(1).unwrap(),
            t0,
        );

        let _ = c.start(t0).unwrap();
        // Wrong dst_socket_id ignored before Connected.
        let bad_dst = SrtSessionEngine::build_induction_response(ip, 20, 1, 999, 1, 0);
        assert!(c.on_packet(bad_dst, t0).unwrap().is_empty());
        assert_eq!(c.state(), SrtState::InductionSent);

        // Handshake completes.
        let ind = SrtSessionEngine::build_induction_response(ip, 20, 0x3333, 10, 1, 0);
        let SrtAction::SendPacket(SrtPacket::Control(ctrl)) =
            c.on_packet(ind, t0).unwrap().remove(0)
        else {
            panic!("expected concl");
        };
        let SrtControlCif::Handshake(hs) = ctrl.cif else {
            panic!("expected hs");
        };
        let rsp = l
            .accept_conclusion(&hs, t0)
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .unwrap();
        c.on_packet(rsp, t0).unwrap();

        // Idle next_deadline should NOT wake every 10ms when no unacked recv exists.
        assert!(l.next_deadline(t0) >= t0 + Duration::from_millis(500));

        // Send one packet -> listener has unacked recv -> emits Full ACK -> AckAck updates EWMA RTT.
        let p = c
            .send_payload(Bytes::from_static(b"hi"), t0)
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .unwrap();
        // Send buffer oldest expiry is reflected in next_deadline.
        assert!(c.next_deadline(t0) <= t0 + Duration::from_millis(120));

        l.on_packet(p, t0).unwrap();
        assert!(l.next_deadline(t0) <= t0 + Duration::from_millis(10));
        let full_ack = l
            .poll(t0 + Duration::from_millis(15))
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .expect("expected Full ACK");
        let ackack = c
            .on_packet(full_ack, t0 + Duration::from_millis(30))
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .expect("expected AckAck");
        l.on_packet(ackack, t0 + Duration::from_millis(45)).unwrap();
        assert_eq!(l.rtt_us(), 30_000);
        assert_ne!(csprng_socket_id().unwrap(), 0);
        let _ = csprng_initial_seq().unwrap();
    }
}
