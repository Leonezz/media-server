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
pub use tsbpd::{SrtDelivery, TsbpdReceiver, compact_nak_entries};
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
        listener_cfg.key_len = KmKeyLen::Aes256;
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
                SrtAction::DeliverPayload(b) => Some(b.payload),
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
        wrong_cfg.key_len = KmKeyLen::Aes256;
        let mut wrong_listener = SrtSessionEngine::new(wrong_cfg, SeqNumber::new(1).unwrap(), t0);
        assert_eq!(
            wrong_listener.accept_conclusion(&c_cif, t0).unwrap_err(),
            SrtRejectReason::BadSecret
        );
    }

    #[test]
    fn srt_url_parser_validates_and_redacts() {
        assert_eq!(
            SrtTargetUrl::parse("srt://[::1]:9000").unwrap().host,
            ::url::Host::<String>::Ipv6(std::net::Ipv6Addr::LOCALHOST)
        );
        let v6 = SrtTargetUrl::parse("srt://[::1]:9000?mode=listener").unwrap();
        assert_eq!(
            v6.host,
            ::url::Host::<String>::Ipv6(std::net::Ipv6Addr::LOCALHOST)
        );
        assert_eq!(v6.mode, SrtMode::Listener);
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
    fn shutdown_releases_early_packets_only_up_to_the_first_gap() {
        let now = Instant::now();
        let mut r = TsbpdReceiver::new(
            32,
            Duration::from_secs(1),
            true,
            SeqNumber::new(100).unwrap(),
        );
        for (seq, payload) in [(100, b"a"), (101, b"b"), (103, b"d")] {
            r.insert(
                SeqNumber::new(seq).unwrap(),
                seq,
                Bytes::from_static(payload),
                now,
            )
            .unwrap();
        }
        assert!(r.poll_deliver(now).is_empty());
        assert_eq!(
            r.finish()
                .into_iter()
                .map(|p| p.payload)
                .collect::<Vec<_>>(),
            [Bytes::from_static(b"a"), Bytes::from_static(b"b")]
        );
        assert!(r.finish().is_empty());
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
            out.into_iter()
                .map(|p| (p.payload[0], p.skipped_before))
                .collect::<Vec<_>>(),
            [(b'a', 0), (b'b', 0), (b'd', 1)]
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
    fn caller_distinguishes_kmrsp_failure_states_and_missing_response() {
        use srt_formats::{HsExtension, KmErrorCode, KmPayload};

        let t0 = Instant::now();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let mut caller_cfg = SrtSessionConfig::caller(101, ip, ip);
        caller_cfg.passphrase = Some(Passphrase::try_new("super-secret-pass").unwrap());

        let conclusion = srt_formats::SrtControlPacket {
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
        };
        for status in [
            None,
            Some(KmErrorCode::Unsecured),
            Some(KmErrorCode::NoSecret),
            Some(KmErrorCode::BadSecret),
            Some(KmErrorCode::BadCryptoMode),
            Some(KmErrorCode::Unknown(99)),
        ] {
            let mut caller =
                SrtSessionEngine::new(caller_cfg.clone(), SeqNumber::new(10).unwrap(), t0);
            caller.start(t0).unwrap();
            let induction = SrtSessionEngine::build_induction_response(ip, 202, 0x1111, 101, 10, 0);
            caller.on_packet(induction, t0).unwrap();
            let mut response = conclusion.clone();
            if let Some(code) = status {
                let SrtControlCif::Handshake(hs) = &mut response.cif else {
                    unreachable!()
                };
                hs.extension_field |= srt_formats::hs_ext_flags::KMREQ;
                hs.extensions
                    .push(HsExtension::KmRsp(KmPayload::Error(code)));
            }
            let error = caller
                .on_packet(SrtPacket::Control(response), t0)
                .unwrap_err();
            match status {
                None | Some(KmErrorCode::Unsecured | KmErrorCode::NoSecret) => {
                    assert!(matches!(error, SrtProtoError::Unsecure));
                }
                Some(KmErrorCode::BadSecret) => assert!(matches!(error, SrtProtoError::BadSecret)),
                Some(KmErrorCode::BadCryptoMode | KmErrorCode::Unknown(_)) => {
                    assert!(matches!(error, SrtProtoError::Crypto(_)));
                }
            }
            assert_eq!(caller.state(), SrtState::Closed);
            assert!(!caller.is_encrypted());
        }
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
                SrtAction::DeliverPayload(b) => Some(b.payload),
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

    fn connect_pair(
        caller_cfg: SrtSessionConfig,
        listener_cfg: SrtSessionConfig,
        seq: u32,
        t0: Instant,
    ) -> (SrtSessionEngine, SrtSessionEngine) {
        let ip = caller_cfg.local_ip;
        let cid = caller_cfg.local_socket_id;
        let lid = listener_cfg.local_socket_id;
        let mut caller = SrtSessionEngine::new(caller_cfg, SeqNumber::new(seq).unwrap(), t0);
        let mut listener = SrtSessionEngine::new(listener_cfg, SeqNumber::new(seq).unwrap(), t0);
        let _ = caller.start(t0).unwrap();
        let ind = SrtSessionEngine::build_induction_response(ip, lid, 0x4444, cid, seq, 0);
        let SrtAction::SendPacket(SrtPacket::Control(ctrl)) =
            caller.on_packet(ind, t0).unwrap().remove(0)
        else {
            panic!("expected conclusion");
        };
        let SrtControlCif::Handshake(hs) = ctrl.cif else {
            panic!("expected handshake");
        };
        let rsp = listener
            .accept_conclusion(&hs, t0)
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .unwrap();
        caller.on_packet(rsp, t0).unwrap();
        (caller, listener)
    }

    #[test]
    fn refresh_without_a_secret_replies_with_libsrt_nosecret() {
        use wire_codec::{WireDecode, WireEncode};

        let now = Instant::now();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let (_, mut receiver) = connect_pair(
            SrtSessionConfig::caller(10, ip, ip),
            SrtSessionConfig::listener(20, ip, ip),
            1,
            now,
        );
        // A full KMREQ envelope. No material needs to be processed on this path.
        let mut request = [0; 16 + 56];
        request[0..4].copy_from_slice(&[0xff, 0xff, 0, 3]);
        request[15] = 20;
        request[16..32].copy_from_slice(&[0x12, 0x20, 0x29, 1, 0, 0, 0, 0, 2, 0, 2, 0, 0, 0, 4, 4]);
        let packet = SrtPacket::decode_exact(&request[..]).unwrap();
        let actions = receiver.on_packet(packet, now).unwrap();
        let [SrtAction::SendPacket(reply)] = actions.as_slice() else {
            panic!("expected KMRSP")
        };
        let bytes = reply.encode_to_bytes().unwrap();
        assert_eq!(
            bytes.as_ref(),
            &[
                0xff, 0xff, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 10, 3, 0, 0, 0
            ]
        );
    }

    #[test]
    fn late_handshake_rejection_does_not_close_or_refresh_a_connected_session() {
        let now = Instant::now();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let (mut caller, _) = connect_pair(
            SrtSessionConfig::caller(10, ip, ip),
            SrtSessionConfig::listener(20, ip, ip),
            100,
            now,
        );
        let deadline = caller.idle_deadline();
        let late =
            SrtSessionEngine::build_rejection(20, 10, srt_formats::SrtRejectReason::Backlog, ip, 0);
        assert!(
            caller
                .on_packet(late, now + Duration::from_millis(5))
                .unwrap()
                .is_empty()
        );
        assert_eq!(caller.state(), SrtState::Connected);
        assert_eq!(caller.idle_deadline(), deadline);
    }

    #[test]
    fn shutdown_distinguishes_contiguous_eof_from_unrecovered_loss() {
        let now = Instant::now();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        for gap in [false, true] {
            let (mut sender, mut receiver) = connect_pair(
                SrtSessionConfig::caller(101, ip, ip),
                SrtSessionConfig::listener(202, ip, ip),
                100,
                now,
            );
            for payload in [b"a", b"b", b"c"] {
                let SrtAction::SendPacket(packet) = sender
                    .send_payload(Bytes::from_static(payload), now)
                    .unwrap()
                    .remove(0)
                else {
                    panic!("expected a data packet")
                };
                if !gap || payload != b"b" {
                    receiver.on_packet(packet, now).unwrap();
                }
            }
            let SrtAction::SendPacket(fin) = sender.close(now).remove(0) else {
                panic!("expected shutdown")
            };
            let actions = receiver.on_packet(fin, now).unwrap();
            assert!(matches!(actions.last(), Some(SrtAction::Closed(None))));
            let prefix: Vec<_> = actions
                .into_iter()
                .filter_map(|a| match a {
                    SrtAction::DeliverPayload(item) => Some(item.payload[0]),
                    _ => None,
                })
                .collect();
            assert_eq!(prefix, if gap { &b"a"[..] } else { &b"abc"[..] });
            assert_eq!(receiver.has_receive_gap(), gap);
        }
    }

    #[test]
    fn sender_drop_at_shutdown_cannot_certify_a_clean_tail() {
        let now = Instant::now();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let (mut sender, mut receiver) = connect_pair(
            SrtSessionConfig::caller(101, ip, ip),
            SrtSessionConfig::listener(202, ip, ip),
            100,
            now,
        );
        let SrtAction::SendPacket(first) = sender
            .send_payload(Bytes::from_static(b"prefix"), now)
            .unwrap()
            .remove(0)
        else {
            panic!("expected data")
        };
        receiver.on_packet(first, now).unwrap();
        // Acknowledge only the prefix. No subsequent data arrives to open a NAK gap.
        let ack_at = now + Duration::from_millis(25);
        for action in receiver.poll(ack_at).unwrap() {
            if let SrtAction::SendPacket(packet) = action {
                sender.on_packet(packet, ack_at).unwrap();
            }
        }
        sender
            .send_payload(Bytes::from_static(b"lost"), ack_at)
            .unwrap();
        let late = now + Duration::from_millis(500);
        let mut actions = receiver.poll(late).unwrap();
        let drop_req = sender.poll(late).unwrap().into_iter().find_map(|action| match action {
            SrtAction::SendPacket(SrtPacket::Control(ctrl))
                if matches!(&ctrl.cif, SrtControlCif::DropReq(dr) if dr.first_seq.get() == 101 && dr.last_seq.get() == 101) => Some(SrtPacket::Control(ctrl)),
            _ => None,
        }).expect("sender must expire the unacknowledged tail");
        receiver.on_packet(drop_req, late).unwrap();
        let SrtAction::SendPacket(fin) = sender.close(late).remove(0) else {
            panic!("expected shutdown")
        };
        actions.extend(receiver.on_packet(fin, late).unwrap());
        assert_eq!(
            actions
                .iter()
                .filter(|action| matches!(action, SrtAction::DeliverPayload(_)))
                .count(),
            1
        );
        assert!(receiver.has_receive_gap());
    }

    #[test]
    fn skipped_positions_are_reported_once_in_delivery_order() {
        let now = Instant::now();
        let seq = |n| SeqNumber::new(n).unwrap();
        let mut r = TsbpdReceiver::new(32, Duration::ZERO, true, seq(100));
        // A request may precede the very first packet. Late arrivals cannot
        // rewind the skipped range or clear the pending loss.
        r.apply_drop_req(seq(100), seq(101));
        for n in [100, 102, 104, 105] {
            r.insert(seq(n), 0, Bytes::from(vec![n as u8]), now)
                .unwrap();
        }
        assert_eq!(
            r.poll_deliver(now)
                .into_iter()
                .map(|p| (p.payload[0], p.skipped_before))
                .collect::<Vec<_>>(),
            [(102, 2), (104, 1), (105, 0)]
        );
        assert!(!r.has_incomplete_tail());
        // An out-of-order tail request records a loss even without a later
        // packet. Repeating it does not make the skipped range any larger.
        for _ in 0..2 {
            r.apply_drop_req(seq(107), seq(107));
        }
        assert!(r.finish().is_empty());
        assert!(r.has_incomplete_tail());
        for n in [106, 108] {
            r.insert(seq(n), 0, Bytes::from(vec![n as u8]), now)
                .unwrap();
        }
        assert_eq!(
            r.finish()
                .into_iter()
                .map(|p| (p.payload[0], p.skipped_before))
                .collect::<Vec<_>>(),
            [(106, 0), (108, 1)]
        );
        assert!(!r.has_incomplete_tail());
    }

    #[test]
    fn out_of_order_packet_never_spins_full_ack_deadline() {
        let t0 = Instant::now();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let (mut caller, mut listener) = connect_pair(
            SrtSessionConfig::caller(10, ip, ip),
            SrtSessionConfig::listener(20, ip, ip),
            100,
            t0,
        );

        // Drop seq 100, deliver only seq 101 (out-of-order).
        let _p100 = caller
            .send_payload(Bytes::from_static(b"p100"), t0)
            .unwrap();
        let p101 = caller
            .send_payload(Bytes::from_static(b"p101"), t0 + Duration::from_millis(2))
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .unwrap();
        listener
            .on_packet(p101, t0 + Duration::from_millis(2))
            .unwrap();

        // Contiguous ACK prefix cannot advance, so the 10ms full-ACK deadline must not arm.
        assert!(
            listener.next_deadline(t0 + Duration::from_millis(2)) > t0 + Duration::from_millis(12)
        );

        // Even after advancing past 10ms (and across multiple ticks), poll() always leaves next_deadline > now.
        for ms in [15u64, 30, 50, 150, 500] {
            let now = t0 + Duration::from_millis(ms);
            let _ = listener.poll(now).unwrap();
            assert!(
                listener.next_deadline(now) > now,
                "next_deadline <= now at {ms}ms"
            );
        }
    }

    #[test]
    fn tlpktdrop_false_returns_none_deadline_when_head_missing() {
        let t0 = Instant::now();
        let mut r = TsbpdReceiver::new(
            64,
            Duration::from_millis(40),
            false,
            SeqNumber::new(10).unwrap(),
        );
        // Receive seq 11 while head-of-line seq 10 is missing.
        let _ = r
            .insert(
                SeqNumber::new(11).unwrap(),
                0,
                Bytes::from_static(b"later"),
                t0,
            )
            .unwrap();
        assert_eq!(r.next_delivery_deadline(), None);
        // Even far past delivery_at, deadline remains None and nothing is skipped.
        assert!(r.poll_deliver(t0 + Duration::from_secs(5)).is_empty());
        assert_eq!(r.next_delivery_deadline(), None);

        // Once head-of-line seq 10 arrives, delivery deadline becomes Some.
        let _ = r
            .insert(
                SeqNumber::new(10).unwrap(),
                0,
                Bytes::from_static(b"head"),
                t0 + Duration::from_millis(5),
            )
            .unwrap();
        assert!(r.next_delivery_deadline().is_some());
    }

    #[test]
    fn dropreq_alternating_single_seq_stays_strictly_bounded() {
        let mut r = TsbpdReceiver::new(
            64,
            Duration::from_millis(40),
            true,
            SeqNumber::new(0).unwrap(),
        );
        // Alternating single-seq DROPREQs spanning far beyond both capacity and 256.
        for i in (1u32..4000).step_by(2) {
            let s = SeqNumber::new(i).unwrap();
            r.apply_drop_req(s, s);
        }
        assert!(
            r.dropped_ranges_len() <= 256,
            "dropped_ranges grew unboundedly: {}",
            r.dropped_ranges_len()
        );
        // Specifically, non-head DROPREQs outside capacity=64 must all be rejected.
        assert!(r.dropped_ranges_len() <= 32);

        // Larger capacity (1024) also stays bounded by capacity.max(256).
        let mut r_large = TsbpdReceiver::new(
            1024,
            Duration::from_millis(40),
            true,
            SeqNumber::new(0).unwrap(),
        );
        for i in (1u32..10_000).step_by(2) {
            let s = SeqNumber::new(i).unwrap();
            r_large.apply_drop_req(s, s);
        }
        assert!(r_large.dropped_ranges_len() <= 1024);

        // Wrapped-around garbage first seq before next_deliver_seq must not drop head.
        let mut r_wrap = TsbpdReceiver::new(
            64,
            Duration::from_millis(40),
            true,
            SeqNumber::new(100).unwrap(),
        );
        let far_future = SeqNumber::new(100 + (srt_formats::SEQ_HALF as u32) + 50).unwrap();
        r_wrap.apply_drop_req(far_future, SeqNumber::new(105).unwrap());
        assert_eq!(r_wrap.next_deliver_seq(), SeqNumber::new(100).unwrap());
    }

    #[test]
    fn responder_rejects_kmreq_cipher_and_key_len_downgrade() {
        let t0 = Instant::now();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let pass = Passphrase::try_new("super-secret-pass").unwrap();

        let make_conclusion = |cipher: KmCipher, key_len: KmKeyLen| {
            let mut c_cfg = SrtSessionConfig::caller(101, ip, ip);
            c_cfg.passphrase = Some(pass.clone());
            c_cfg.cipher = cipher;
            c_cfg.key_len = key_len;
            let mut c = SrtSessionEngine::new(c_cfg, SeqNumber::new(1).unwrap(), t0);
            let _ = c.start(t0).unwrap();
            let ind = SrtSessionEngine::build_induction_response(ip, 202, 0x5555, 101, 1, 0);
            let SrtAction::SendPacket(SrtPacket::Control(ctrl)) =
                c.on_packet(ind, t0).unwrap().remove(0)
            else {
                panic!("expected conclusion");
            };
            let SrtControlCif::Handshake(hs) = ctrl.cif else {
                panic!("expected hs");
            };
            hs
        };

        // Listener expects AES-256-GCM; reject AES-128-GCM and AES-256-CTR.
        let make_listener = || {
            let mut l_cfg = SrtSessionConfig::listener(202, ip, ip);
            l_cfg.passphrase = Some(pass.clone());
            l_cfg.cipher = KmCipher::AesGcm;
            l_cfg.key_len = KmKeyLen::Aes256;
            SrtSessionEngine::new(l_cfg, SeqNumber::new(1).unwrap(), t0)
        };
        let hs_key_downgrade = make_conclusion(KmCipher::AesGcm, KmKeyLen::Aes128);
        assert_eq!(
            make_listener()
                .accept_conclusion(&hs_key_downgrade, t0)
                .unwrap_err(),
            SrtRejectReason::Unsecure
        );
        let hs_cipher_downgrade = make_conclusion(KmCipher::AesCtr, KmKeyLen::Aes256);
        assert_eq!(
            make_listener()
                .accept_conclusion(&hs_cipher_downgrade, t0)
                .unwrap_err(),
            SrtRejectReason::Unsecure
        );

        // Rendezvous responder also rejects KMREQ downgrade.
        let mut r_cfg = SrtSessionConfig::caller(50, ip, ip);
        r_cfg.mode = SrtMode::Rendezvous;
        r_cfg.passphrase = Some(pass.clone());
        r_cfg.cipher = KmCipher::AesGcm;
        r_cfg.key_len = KmKeyLen::Aes256;
        let mut rdv = SrtSessionEngine::new(r_cfg, SeqNumber::new(1).unwrap(), t0);
        let _ = rdv.start(t0).unwrap();
        let pkt = SrtPacket::Control(srt_formats::SrtControlPacket {
            header: srt_formats::ControlPacketHeader {
                control_type: srt_formats::ControlType::Handshake,
                subtype: 0,
                type_specific_info: 0,
                timestamp_us: 0,
                dst_socket_id: 50,
            },
            cif: SrtControlCif::Handshake(hs_key_downgrade),
        });
        let acts = rdv.on_packet(pkt, t0).unwrap();
        assert!(
            acts.iter()
                .any(|a| matches!(a, SrtAction::Closed(Some(SrtRejectReason::Unsecure))))
        );
    }

    #[test]
    fn key_refresh_preannounces_and_flips_only_after_matching_kmrsp() {
        let t0 = Instant::now();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let pass = Passphrase::try_new("super-secret-pass").unwrap();
        let mut c_cfg = SrtSessionConfig::caller(111, ip, ip);
        c_cfg.passphrase = Some(pass.clone());
        c_cfg.cipher = KmCipher::AesGcm;
        c_cfg.key_len = KmKeyLen::Aes128;
        let mut l_cfg = SrtSessionConfig::listener(222, ip, ip);
        l_cfg.passphrase = Some(pass);
        l_cfg.cipher = KmCipher::AesGcm;
        l_cfg.key_len = KmKeyLen::Aes128;
        let (mut caller, mut listener) = connect_pair(c_cfg, l_cfg, 1, t0);

        let km_req = caller
            .initiate_key_refresh(t0)
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .unwrap();

        // Before KMRSP arrives, sender MUST stay on Even slot.
        let pkt_before = caller
            .send_payload(
                Bytes::from_static(b"still-even"),
                t0 + Duration::from_millis(5),
            )
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .unwrap();
        assert!(matches!(
            pkt_before,
            SrtPacket::Data(ref d) if d.header.encryption == srt_formats::KeySpec::Even
        ));
        // Listener that has NOT received KMREQ yet still decrypts it cleanly!
        listener
            .on_packet(pkt_before, t0 + Duration::from_millis(5))
            .unwrap();

        // Retransmit KMREQ after retry interval when KMRSP hasn't arrived.
        let retry_km = caller
            .poll(t0 + Duration::from_millis(260))
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .expect("expected KMREQ retransmission");
        assert!(matches!(
            retry_km,
            SrtPacket::Control(ref c) if matches!(c.cif, SrtControlCif::KmReq(_))
        ));

        // Mismatched KMRSP must NOT flip active_key.
        let SrtPacket::Control(ref req_ctrl) = km_req else {
            panic!("expected control");
        };
        let SrtControlCif::KmReq(srt_formats::KmPayload::Message(ref req_msg)) = req_ctrl.cif
        else {
            panic!("expected KmReq message");
        };
        let mut wrong_msg = req_msg.clone();
        wrong_msg.wrapped_keys = srt_formats::RedactedWrappedKeys(Bytes::from(vec![0u8; 24]));
        let wrong_rsp = SrtPacket::Control(srt_formats::SrtControlPacket {
            header: srt_formats::ControlPacketHeader {
                control_type: srt_formats::ControlType::UserDefined,
                subtype: 4,
                type_specific_info: 0,
                timestamp_us: 0,
                dst_socket_id: 111,
            },
            cif: SrtControlCif::KmRsp(srt_formats::KmPayload::Message(wrong_msg)),
        });
        caller
            .on_packet(wrong_rsp, t0 + Duration::from_millis(265))
            .unwrap();
        let pkt_after_wrong = caller
            .send_payload(
                Bytes::from_static(b"still-even-2"),
                t0 + Duration::from_millis(270),
            )
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .unwrap();
        assert!(matches!(
            pkt_after_wrong,
            SrtPacket::Data(ref d) if d.header.encryption == srt_formats::KeySpec::Even
        ));

        // Now deliver KMREQ to listener and feed matching KMRSP back to caller -> flips to Odd!
        let km_rsp = listener
            .on_packet(retry_km, t0 + Duration::from_millis(275))
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .unwrap();
        caller
            .on_packet(km_rsp, t0 + Duration::from_millis(280))
            .unwrap();
        let pkt_odd = caller
            .send_payload(
                Bytes::from_static(b"now-odd"),
                t0 + Duration::from_millis(285),
            )
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .unwrap();
        assert!(matches!(
            pkt_odd,
            SrtPacket::Data(ref d) if d.header.encryption == srt_formats::KeySpec::Odd
        ));
        listener
            .on_packet(pkt_odd, t0 + Duration::from_millis(290))
            .unwrap();

        // KMRSP(Error) during a subsequent refresh aborts pending key and leaves Odd active.
        let _ = caller
            .initiate_key_refresh(t0 + Duration::from_millis(300))
            .unwrap();
        let err_rsp = SrtPacket::Control(srt_formats::SrtControlPacket {
            header: srt_formats::ControlPacketHeader {
                control_type: srt_formats::ControlType::UserDefined,
                subtype: 4,
                type_specific_info: 0,
                timestamp_us: 0,
                dst_socket_id: 111,
            },
            cif: SrtControlCif::KmRsp(srt_formats::KmPayload::Error(
                srt_formats::KmErrorCode::BadSecret,
            )),
        });
        assert!(matches!(
            caller.on_packet(err_rsp, t0 + Duration::from_millis(305)),
            Err(SrtProtoError::BadSecret)
        ));
        let pkt_still_odd = caller
            .send_payload(
                Bytes::from_static(b"stay-odd"),
                t0 + Duration::from_millis(310),
            )
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .unwrap();
        assert!(matches!(
            pkt_still_odd,
            SrtPacket::Data(ref d) if d.header.encryption == srt_formats::KeySpec::Odd
        ));
    }

    #[test]
    fn key_refresh_clears_pending_after_max_attempts_and_mints_fresh_sek() {
        let t0 = Instant::now();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let pass = Passphrase::try_new("super-secret-pass").unwrap();
        let mut c_cfg = SrtSessionConfig::caller(311, ip, ip);
        c_cfg.passphrase = Some(pass.clone());
        c_cfg.cipher = KmCipher::AesGcm;
        c_cfg.key_len = KmKeyLen::Aes128;
        c_cfg.idle_timeout = Duration::from_secs(30);
        let mut l_cfg = SrtSessionConfig::listener(422, ip, ip);
        l_cfg.passphrase = Some(pass);
        l_cfg.cipher = KmCipher::AesGcm;
        l_cfg.key_len = KmKeyLen::Aes128;
        l_cfg.idle_timeout = Duration::from_secs(30);
        let (mut caller, _listener) = connect_pair(c_cfg, l_cfg, 1, t0);

        let first_km = match caller
            .initiate_key_refresh(t0)
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(SrtPacket::Control(c)) => Some(c.cif),
                _ => None,
            })
            .expect("expected initial KMREQ")
        {
            SrtControlCif::KmReq(srt_formats::KmPayload::Message(msg)) => msg,
            other => panic!("expected KmReq message, got {other:?}"),
        };

        // Attempts 2..=20 retransmit the same KMREQ.
        for step in 1..=19u64 {
            let acts = caller.poll(t0 + Duration::from_millis(260 * step)).unwrap();
            let retry_km = acts
                .into_iter()
                .find_map(|a| match a {
                    SrtAction::SendPacket(SrtPacket::Control(c)) => match c.cif {
                        SrtControlCif::KmReq(srt_formats::KmPayload::Message(msg)) => Some(msg),
                        _ => None,
                    },
                    _ => None,
                })
                .expect("expected KMREQ retry");
            assert_eq!(retry_km.wrapped_keys.0, first_km.wrapped_keys.0);
        }

        // Poll after attempt 20 clears pending_km_refresh and emits no further KMREQ retry.
        let exhausted_acts = caller.poll(t0 + Duration::from_millis(260 * 20)).unwrap();
        assert!(!exhausted_acts.iter().any(|a| matches!(
            a,
            SrtAction::SendPacket(SrtPacket::Control(c))
                if matches!(c.cif, SrtControlCif::KmReq(_))
        )));

        // A subsequent initiate_key_refresh() must mint a brand-new SEK instead of replaying stale km_msg.
        let fresh_km = match caller
            .initiate_key_refresh(t0 + Duration::from_millis(260 * 21))
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(SrtPacket::Control(c)) => Some(c.cif),
                _ => None,
            })
            .expect("expected fresh KMREQ")
        {
            SrtControlCif::KmReq(srt_formats::KmPayload::Message(msg)) => msg,
            other => panic!("expected KmReq message, got {other:?}"),
        };
        assert_ne!(fresh_km.wrapped_keys.0, first_km.wrapped_keys.0);
    }

    #[test]
    fn simultaneous_kmreq_overwrite_prevents_stale_kmrsp_promotion() {
        let t0 = Instant::now();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let pass = Passphrase::try_new("super-secret-pass").unwrap();
        let mut c_cfg = SrtSessionConfig::caller(511, ip, ip);
        c_cfg.passphrase = Some(pass.clone());
        c_cfg.cipher = KmCipher::AesGcm;
        c_cfg.key_len = KmKeyLen::Aes128;
        let mut l_cfg = SrtSessionConfig::listener(622, ip, ip);
        l_cfg.passphrase = Some(pass.clone());
        l_cfg.cipher = KmCipher::AesGcm;
        l_cfg.key_len = KmKeyLen::Aes128;
        let (mut caller, mut listener) = connect_pair(c_cfg, l_cfg, 1, t0);

        // Both peers simultaneously initiate a refresh for the inactive Odd slot.
        let caller_kmreq = caller
            .initiate_key_refresh(t0)
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(SrtPacket::Control(c)) => match c.cif {
                    SrtControlCif::KmReq(srt_formats::KmPayload::Message(msg)) => Some(msg),
                    _ => None,
                },
                _ => None,
            })
            .expect("expected caller KMREQ");
        let listener_kmreq = listener
            .initiate_key_refresh(t0)
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .expect("expected listener KMREQ");

        // Incoming valid KMREQ from listener overwrites caller's Odd slot and clears pending state
        // without scrubbing listener's newly installed SEK.
        let listener_kmrsp = caller
            .on_packet(listener_kmreq, t0 + Duration::from_millis(5))
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .expect("expected KMRSP for listener KMREQ");

        // A stale KMRSP matching caller's original KMREQ must NOT promote listener's SEK as active_key.
        let stale_rsp = SrtPacket::Control(srt_formats::SrtControlPacket {
            header: srt_formats::ControlPacketHeader {
                control_type: srt_formats::ControlType::UserDefined,
                subtype: 4,
                type_specific_info: 0,
                timestamp_us: 0,
                dst_socket_id: 511,
            },
            cif: SrtControlCif::KmRsp(srt_formats::KmPayload::Message(caller_kmreq.clone())),
        });
        caller
            .on_packet(stale_rsp, t0 + Duration::from_millis(10))
            .unwrap();

        let caller_pkt = caller
            .send_payload(
                Bytes::from_static(b"stay-on-even"),
                t0 + Duration::from_millis(15),
            )
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .unwrap();
        assert!(matches!(
            caller_pkt,
            SrtPacket::Data(ref d) if d.header.encryption == srt_formats::KeySpec::Even
        ));

        // Listener commits Odd and sends encrypted data; caller MUST still decrypt it cleanly.
        listener
            .on_packet(listener_kmrsp, t0 + Duration::from_millis(20))
            .unwrap();
        let listener_odd_pkt = listener
            .send_payload(
                Bytes::from_static(b"listener-odd-ok"),
                t0 + Duration::from_millis(25),
            )
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .unwrap();
        assert!(matches!(
            listener_odd_pkt,
            SrtPacket::Data(ref d) if d.header.encryption == srt_formats::KeySpec::Odd
        ));
        let mut delivered = caller
            .on_packet(listener_odd_pkt, t0 + Duration::from_millis(30))
            .unwrap();
        delivered.extend(caller.poll(t0 + Duration::from_millis(200)).unwrap());
        assert!(delivered.iter().any(|a| matches!(
            a,
            SrtAction::DeliverPayload(p) if p.payload.as_ref() == b"listener-odd-ok"
        )));

        // Also verify KeySpec::InvalidOrBoth clears pending state for Odd slot.
        let second_caller_kmreq = caller
            .initiate_key_refresh(t0 + Duration::from_millis(210))
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(SrtPacket::Control(c)) => match c.cif {
                    SrtControlCif::KmReq(srt_formats::KmPayload::Message(msg)) => Some(msg),
                    _ => None,
                },
                _ => None,
            })
            .expect("expected second caller KMREQ");
        let kek = derive_kek(&pass, &second_caller_kmreq.salt.0, KmKeyLen::Aes128);
        let dual_wrapped = aes_kw_wrap(&kek, &[0xAB; 32]).unwrap();
        let dual_msg = srt_formats::KmMessage {
            key_spec: srt_formats::KeySpec::InvalidOrBoth,
            wrapped_keys: srt_formats::RedactedWrappedKeys(Bytes::from(dual_wrapped)),
            ..second_caller_kmreq.clone()
        };
        let dual_req = SrtPacket::Control(srt_formats::SrtControlPacket {
            header: srt_formats::ControlPacketHeader {
                control_type: srt_formats::ControlType::UserDefined,
                subtype: 3,
                type_specific_info: 0,
                timestamp_us: 0,
                dst_socket_id: 511,
            },
            cif: SrtControlCif::KmReq(srt_formats::KmPayload::Message(dual_msg)),
        });
        caller
            .on_packet(dual_req, t0 + Duration::from_millis(215))
            .unwrap();
        let stale_rsp_2 = SrtPacket::Control(srt_formats::SrtControlPacket {
            header: srt_formats::ControlPacketHeader {
                control_type: srt_formats::ControlType::UserDefined,
                subtype: 4,
                type_specific_info: 0,
                timestamp_us: 0,
                dst_socket_id: 511,
            },
            cif: SrtControlCif::KmRsp(srt_formats::KmPayload::Message(second_caller_kmreq)),
        });
        caller
            .on_packet(stale_rsp_2, t0 + Duration::from_millis(220))
            .unwrap();
        let still_even_pkt = caller
            .send_payload(
                Bytes::from_static(b"still-even-after-dual"),
                t0 + Duration::from_millis(225),
            )
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .unwrap();
        assert!(matches!(
            still_even_pkt,
            SrtPacket::Data(ref d) if d.header.encryption == srt_formats::KeySpec::Even
        ));
    }
}
