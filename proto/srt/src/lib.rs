//! Pure Sans-I/O SRT v1.5 protocol engine crate.

pub mod crypto;
pub mod engine;
pub mod errors;
pub mod send_buffer;
pub mod syn_cookie;
pub mod tsbpd;
pub mod url;

pub use crypto::{HaicryptContext, Passphrase, aes_kw_unwrap, aes_kw_wrap, derive_kek};
pub use engine::{
    SRT_DEFAULT_FC, SRT_DEFAULT_MTU, SRT_MAX_LIVE_PAYLOAD, SRT_VERSION_1_5_0, SrtAction,
    SrtEstablishedInfo, SrtSessionConfig, SrtSessionEngine, SrtState,
};
pub use errors::{SrtProtoError, SrtProtoResult};
pub use send_buffer::{BufferedPacket, SendBuffer};
pub use syn_cookie::SynCookieGenerator;
pub use tsbpd::{TsbpdReceiver, compact_nak_entries};
pub use url::{DEFAULT_SRT_LATENCY_MS, DEFAULT_SRT_TIMEOUT_MS, SrtMode, SrtTargetUrl};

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
    }
}
