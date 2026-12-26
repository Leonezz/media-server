//! Sans-I/O GB/T 28181 SIP state machines and Digest / GB 35114 authentication.

pub mod device;
pub mod digest;
pub mod errors;
pub mod server;

pub use device::{ActiveDeviceMedia, Gb28181DeviceConfig, Gb28181DeviceEngine, Gb28181DeviceEvent};
pub use digest::{
    DigestAlgorithm, DigestChallengeManager, DigestParams, Gb35114Verifier,
    build_digest_authorization, compute_digest_response, constant_time_eq,
};
pub use errors::{SipProtoError, SipProtoResult};
pub use server::{
    ActiveInviteDialog, Gb28181ServerEngine, Gb28181ServerEngineConfig, Gb28181ServerEvent,
    MAX_REGISTERED_DEVICES, OutboundSipMessage, RegisteredDevice,
};

/// URI host and Via sent-by use a bracketed IPv6 literal. SDP carries the bare address.
fn sip_host(host: &str) -> std::borrow::Cow<'_, str> {
    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{host}]").into()
    } else {
        host.into()
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        sync::Arc,
        time::{Duration, Instant},
    };

    use sip_formats::{
        GbDeviceId, GbMediaTransport, GbPtzAction, GbPtzCommand, SipAuthHeader, SipMessage,
        SipMethod,
    };

    use super::*;

    struct TestGb35114Verifier;
    impl Gb35114Verifier for TestGb35114Verifier {
        fn verify_auth(
            &self,
            _device_id: &str,
            method: &str,
            _body: &str,
            issued_nonce: &str,
            auth: &SipAuthHeader,
        ) -> bool {
            method == "REGISTER"
                && !issued_nonce.is_empty()
                && auth.nonce.as_deref() == Some(issued_nonce)
                && auth.signature.as_deref() == Some("valid-sm2-sig")
        }
    }

    #[test]
    fn register_digest_md5_and_sha256_catalog_ptz_invite_bye() {
        for alg in [DigestAlgorithm::Md5, DigestAlgorithm::Sha256] {
            let now = Instant::now();
            let srv_id = GbDeviceId::try_new("34020000002000000001").unwrap();
            let dev_id = GbDeviceId::try_new("34020000001180000001").unwrap();
            let ch_id = GbDeviceId::try_new("34020000001320000001").unwrap();
            let mut srv_cfg =
                Gb28181ServerEngineConfig::new(srv_id.clone(), "3402000000", "127.0.0.1", 5060);
            srv_cfg.shared_password = Some("secret123".to_owned());
            srv_cfg.digest_algorithm = alg;
            let mut srv = Gb28181ServerEngine::new(srv_cfg);
            let mut dev = Gb28181DeviceEngine::new(Gb28181DeviceConfig {
                device_id: dev_id.clone(),
                channel_id: ch_id.clone(),
                password: "secret123".to_owned(),
                server_id: srv_id,
                server_domain: "3402000000".to_owned(),
                expected_media_ip: "127.0.0.1".parse().unwrap(),
                local_host: "127.0.0.1".to_owned(),
                local_port: 5061,
                transport: "UDP".to_owned(),
                expires_secs: 3600,
                keepalive_interval: Duration::from_secs(30),
                manufacturer: "YAMS".to_owned(),
                model: "Cam".to_owned(),
            });
            let peer: SocketAddr = "127.0.0.1:5061".parse().unwrap();

            // REGISTER -> 401 -> REGISTER(Digest) -> 200 OK
            let r1 = dev.build_register(None, None).unwrap();
            let ev1 = srv
                .handle_message(now, std::time::UNIX_EPOCH, peer, "UDP", r1)
                .unwrap();
            let challenge = match &ev1[0] {
                Gb28181ServerEvent::Send(o) => o.message.clone(),
                other => panic!("expected 401 Send, got {other:?}"),
            };
            let dev_ev = dev.handle_message(challenge).unwrap();
            let r2 = match &dev_ev[0] {
                Gb28181DeviceEvent::Send(m) => m.clone(),
                other => panic!("expected auth REGISTER, got {other:?}"),
            };
            let ev2 = srv
                .handle_message(now, std::time::UNIX_EPOCH, peer, "UDP", r2)
                .unwrap();
            let ok = match &ev2[0] {
                Gb28181ServerEvent::Send(o) => o.message.clone(),
                other => panic!("expected 200 OK, got {other:?}"),
            };
            assert!(matches!(
                dev.handle_message(ok).unwrap()[0],
                Gb28181DeviceEvent::Registered
            ));
            assert!(dev.is_registered());

            // Catalog query -> response -> updated
            let (_, q) = srv.build_catalog_query(&dev_id).unwrap();
            let dev_cat = dev.handle_message(q.message).unwrap();
            let cat_resp = match &dev_cat[1] {
                Gb28181DeviceEvent::Send(m) => m.clone(),
                other => panic!("expected catalog response, got {other:?}"),
            };
            let srv_cat = srv
                .handle_message(now, std::time::UNIX_EPOCH, peer, "UDP", cat_resp)
                .unwrap();
            assert!(srv_cat.iter().any(|e| matches!(e, Gb28181ServerEvent::CatalogUpdated { items, .. } if items.len() == 1)));

            // PTZ command
            let ptz = GbPtzCommand {
                address: 1,
                action: GbPtzAction::ZoomIn { speed: 5 },
            };
            let ptz_msg = srv.build_ptz_control(&dev_id, &ch_id, ptz).unwrap();
            let dev_ptz = dev.handle_message(ptz_msg.message).unwrap();
            assert!(
                dev_ptz
                    .iter()
                    .any(|e| matches!(e, Gb28181DeviceEvent::PtzReceived(p) if *p == ptz))
            );

            // INVITE -> 200 OK -> ACK -> StartMedia -> BYE
            let (dlg, inv) = srv
                .start_live_invite(
                    now,
                    &dev_id,
                    &ch_id,
                    "127.0.0.1",
                    30_000,
                    GbMediaTransport::TcpPassive,
                )
                .unwrap();
            let dev_inv = dev.handle_message(inv.message).unwrap();
            let inv_ok = match &dev_inv[0] {
                Gb28181DeviceEvent::Send(m) => m.clone(),
                other => panic!("expected 200 OK SDP, got {other:?}"),
            };
            let mut stale = inv_ok.clone();
            stale
                .headers
                .iter_mut()
                .find(|h| h.name == "CSeq")
                .unwrap()
                .value = format!("{} INVITE", dlg.invite_cseq + 1);
            assert!(
                srv.handle_message(now, std::time::UNIX_EPOCH, peer, "UDP", stale)
                    .unwrap()
                    .is_empty()
            );
            assert!(srv.dialog(&dlg.call_id).unwrap().remote_sdp.is_none());
            let srv_ack_ev = srv
                .handle_message(now, std::time::UNIX_EPOCH, peer, "UDP", inv_ok.clone())
                .unwrap();
            let repeated = srv
                .handle_message(now, std::time::UNIX_EPOCH, peer, "UDP", inv_ok)
                .unwrap();
            assert!(matches!(repeated.as_slice(), [Gb28181ServerEvent::Send(_)]));
            let ack = match &srv_ack_ev[0] {
                Gb28181ServerEvent::Send(o) => o.message.clone(),
                other => panic!("expected ACK, got {other:?}"),
            };
            assert!(matches!(
                srv_ack_ev[1],
                Gb28181ServerEvent::MediaDialogEstablished { .. }
            ));
            assert!(dev.awaiting_invite_ack());
            let mut stale = ack.clone();
            stale
                .headers
                .iter_mut()
                .find(|h| h.name == "CSeq")
                .unwrap()
                .value = format!("{} ACK", dlg.invite_cseq + 1);
            assert!(dev.handle_message(stale).unwrap().is_empty());
            let media_ev = dev.handle_message(ack.clone()).unwrap();
            assert!(!dev.awaiting_invite_ack());
            dev.expire_unconfirmed_invite();
            assert!(dev.handle_message(ack).unwrap().is_empty());
            assert!(matches!(media_ev[0], Gb28181DeviceEvent::StartMedia(_)));

            let bye = srv.stop_live_bye(&dlg.call_id).unwrap();
            let bye_ev = dev.handle_message(bye.message).unwrap();
            assert!(
                bye_ev
                    .iter()
                    .any(|e| matches!(e, Gb28181DeviceEvent::StopMedia { .. }))
            );
        }
    }

    #[test]
    fn rejects_wrong_digest_and_verifies_gb35114_hook() {
        let now = Instant::now();
        let mut mgr = DigestChallengeManager::new(
            "3402000000",
            DigestAlgorithm::Md5,
            Duration::from_secs(10),
        )
        .with_gb35114_verifier(Arc::new(TestGb35114Verifier));
        let ch = SipAuthHeader::parse(&mgr.issue_challenge(now, false)).unwrap();
        let bad_hdr = build_digest_authorization(
            &ch,
            "34020000001320000001",
            "wrong",
            "REGISTER",
            "sip:3402000000",
            "00000001",
            "abc",
        )
        .unwrap();
        let bad = SipAuthHeader::parse(&bad_hdr).unwrap();
        assert!(
            mgr.verify(
                now,
                "REGISTER",
                "sip:3402000000",
                "",
                "34020000001320000001",
                Some("right"),
                &bad
            )
            .is_err()
        );

        // Replay protection: valid qop=auth succeeds at nc=00000001, rejects duplicate nc, accepts nc=00000002.
        let ok1 = SipAuthHeader::parse(
            &build_digest_authorization(
                &ch,
                "34020000001320000001",
                "right",
                "REGISTER",
                "sip:3402000000",
                "00000001",
                "abc",
            )
            .unwrap(),
        )
        .unwrap();
        assert!(
            mgr.verify(
                now,
                "REGISTER",
                "sip:3402000000",
                "",
                "34020000001320000001",
                Some("right"),
                &ok1
            )
            .is_ok()
        );
        assert!(
            mgr.verify(
                now,
                "REGISTER",
                "sip:3402000000",
                "",
                "34020000001320000001",
                Some("right"),
                &ok1
            )
            .is_err()
        );

        // Expired nonce returns NonceExpired so server sends stale=true.
        let expired_now = now + Duration::from_secs(11);
        assert!(matches!(
            mgr.verify(
                expired_now,
                "REGISTER",
                "sip:3402000000",
                "",
                "34020000001320000001",
                Some("right"),
                &ok1
            ),
            Err(SipProtoError::NonceExpired)
        ));

        let gb_ch = SipAuthHeader::parse(&mgr.issue_challenge(now, false)).unwrap();
        let gb_nonce = gb_ch.nonce.as_deref().unwrap();
        let gb_ok = SipAuthHeader::parse(&format!(
            "Capability algorithm=SM2, nonce=\"{gb_nonce}\", signature=\"valid-sm2-sig\""
        ))
        .unwrap();
        assert!(
            mgr.verify(
                now,
                "REGISTER",
                "sip:3402000000",
                "",
                "34020000001320000001",
                Some("right"),
                &gb_ok
            )
            .is_ok()
        );
        // Single-use GB 35114 nonce replay must be rejected.
        assert!(matches!(
            mgr.verify(
                now,
                "REGISTER",
                "sip:3402000000",
                "",
                "34020000001320000001",
                Some("right"),
                &gb_ok
            ),
            Err(SipProtoError::AuthFailed { .. })
        ));

        let gb_ch2 = SipAuthHeader::parse(&mgr.issue_challenge(now, false)).unwrap();
        let gb_bad = SipAuthHeader::parse(&format!(
            "Capability algorithm=SM2, nonce=\"{}\", signature=\"bad\"",
            gb_ch2.nonce.as_deref().unwrap()
        ))
        .unwrap();
        assert!(matches!(
            mgr.verify(
                now,
                "REGISTER",
                "sip:3402000000",
                "",
                "34020000001320000001",
                Some("right"),
                &gb_bad
            ),
            Err(SipProtoError::Gb35114Rejected)
        ));

        // Suppress unused warning on SipMessage/SipMethod in test module scope.
        let _ = (SipMessage::response(200, "OK"), SipMethod::Register);
    }

    #[test]
    fn rejects_spoofed_keepalive_catalog_bye_and_caps_ssrc_to_10_digits() {
        let now = Instant::now();
        let srv_id = GbDeviceId::try_new("34020000002000000001").unwrap();
        let dev_id = GbDeviceId::try_new("34020000001180000001").unwrap();
        let ch_id = GbDeviceId::try_new("34020000001320000001").unwrap();
        let mut srv_cfg =
            Gb28181ServerEngineConfig::new(srv_id.clone(), "3402000000", "127.0.0.1", 5060);
        srv_cfg.invite_timeout = Duration::from_secs(5);
        let mut srv = Gb28181ServerEngine::new(srv_cfg);
        let mut dev = Gb28181DeviceEngine::new(Gb28181DeviceConfig {
            device_id: dev_id.clone(),
            channel_id: ch_id.clone(),
            password: String::new(),
            server_id: srv_id,
            server_domain: "3402000000".to_owned(),
            expected_media_ip: "127.0.0.1".parse().unwrap(),
            local_host: "127.0.0.1".to_owned(),
            local_port: 5061,
            transport: "UDP".to_owned(),
            expires_secs: 3600,
            keepalive_interval: Duration::from_secs(30),
            manufacturer: "YAMS".to_owned(),
            model: "Cam".to_owned(),
        });
        let real_peer: SocketAddr = "127.0.0.1:5061".parse().unwrap();
        let evil_peer: SocketAddr = "127.0.0.1:6666".parse().unwrap();

        // Register device.
        let reg = dev.build_register(None, None).unwrap();
        srv.handle_message(now, std::time::UNIX_EPOCH, real_peer, "UDP", reg)
            .unwrap();
        assert_eq!(srv.device(&dev_id).unwrap().contact_addr, real_peer);

        // Spoofed keepalive from evil_peer must not mutate contact_addr or emit Keepalive.
        let ka = dev.build_keepalive().unwrap();
        let evs = srv
            .handle_message(now, std::time::UNIX_EPOCH, evil_peer, "UDP", ka)
            .unwrap();
        assert!(
            !evs.iter()
                .any(|e| matches!(e, Gb28181ServerEvent::Keepalive { .. }))
        );
        assert_eq!(srv.device(&dev_id).unwrap().contact_addr, real_peer);

        // Unregistered catalog response must not emit CatalogUpdated.
        let cat_msg = SipMessage::request(
            SipMethod::Message,
            sip_formats::SipUri::parse("sip:34020000002000000001@127.0.0.1:5060").unwrap(),
        )
        .with_header("Via", "SIP/2.0/UDP 127.0.0.1:6666;branch=z9hG4bK-x")
        .with_header("From", "<sip:34020000009990000001@3402000000>;tag=1")
        .with_header("To", "<sip:34020000002000000001@3402000000>")
        .with_header("Call-ID", "c-unreg")
        .with_header("CSeq", "1 MESSAGE")
        .with_body(
            "Application/MANSCDP+xml",
            "<Response><CmdType>Catalog</CmdType><SN>1</SN><DeviceID>34020000009990000001</DeviceID><SumNum>0</SumNum><DeviceList Num=\"0\"></DeviceList></Response>",
        );
        let cat_evs = srv
            .handle_message(now, std::time::UNIX_EPOCH, evil_peer, "UDP", cat_msg)
            .unwrap();
        assert!(
            !cat_evs
                .iter()
                .any(|e| matches!(e, Gb28181ServerEvent::CatalogUpdated { .. }))
        );

        // Start invite, test spoofed BYE rejection, TcpActive passive handshake, and invite timeout.
        let (dlg, inv) = srv
            .start_live_invite(
                now,
                &dev_id,
                &ch_id,
                "127.0.0.1",
                9,
                GbMediaTransport::TcpActive,
            )
            .unwrap();
        assert_eq!(dlg.ssrc.len(), 10);
        let spoof_bye = SipMessage::request(
            SipMethod::Bye,
            sip_formats::SipUri::parse("sip:34020000002000000001@127.0.0.1:5060").unwrap(),
        )
        .with_header("Via", "SIP/2.0/UDP 127.0.0.1:6666;branch=z9hG4bK-b")
        .with_header("From", "<sip:34020000001320000001@3402000000>;tag=wrong")
        .with_header(
            "To",
            format!("<sip:34020000002000000001@3402000000>;tag={}", dlg.from_tag),
        )
        .with_header("Call-ID", dlg.call_id.clone())
        .with_header("CSeq", "99 BYE");
        let bye_evs = srv
            .handle_message(now, std::time::UNIX_EPOCH, evil_peer, "UDP", spoof_bye)
            .unwrap();
        assert!(
            !bye_evs
                .iter()
                .any(|e| matches!(e, Gb28181ServerEvent::MediaDialogClosed { .. }))
        );
        assert!(srv.dialog(&dlg.call_id).is_some());

        // Verify TcpActive device requests BindPassiveListener and completes with passive port.
        let dev_evs = dev.handle_message(inv.message.clone()).unwrap();
        assert!(matches!(
            dev_evs[0],
            Gb28181DeviceEvent::BindPassiveListener { .. }
        ));
        assert!(dev.handle_message(inv.message.clone()).unwrap().is_empty());
        assert!(dev.complete_passive_invite("stale", 41_235).is_err());
        let ok_msg = dev.complete_passive_invite(&dlg.call_id, 41_234).unwrap();
        let mut next = inv.message.clone();
        next.headers
            .iter_mut()
            .find(|h| h.name == "Call-ID")
            .unwrap()
            .value = "different-call".to_owned();
        assert!(
            matches!(dev.handle_message(next.clone()).unwrap().as_slice(),
            [Gb28181DeviceEvent::Send(msg)] if matches!(msg.start_line, sip_formats::SipStartLine::Response {status_code:486,..}))
        );
        assert!(
            matches!(dev.handle_message(inv.message).unwrap().as_slice(),
            [Gb28181DeviceEvent::Send(msg)] if msg.body == ok_msg.body)
        );
        assert!(ok_msg.body.contains("a=setup:passive"));
        assert!(ok_msg.body.contains("m=video 41234 TCP/RTP/AVP 96"));

        // A lost 200 OK cannot permanently occupy the sole media input.
        assert!(dev.awaiting_invite_ack());
        dev.expire_unconfirmed_invite();
        assert!(!dev.awaiting_invite_ack());
        assert!(matches!(dev.handle_message(next).unwrap().as_slice(),
            [Gb28181DeviceEvent::BindPassiveListener { call_id }] if call_id == "different-call"));

        // Unestablished invite times out in poll_timeouts.
        let closed = srv.poll_timeouts(now + Duration::from_secs(6));
        assert!(closed.iter().any(|e| matches!(e, Gb28181ServerEvent::MediaDialogClosed { call_id, .. } if call_id == &dlg.call_id)));
    }

    #[test]
    fn tcp_disconnect_only_retires_the_current_registration_and_dialog() {
        let now = Instant::now();
        let srv_id = GbDeviceId::try_new("34020000002000000001").unwrap();
        let dev_id = GbDeviceId::try_new("34020000001180000001").unwrap();
        let ch_id = GbDeviceId::try_new("34020000001320000001").unwrap();
        let mut srv_cfg =
            Gb28181ServerEngineConfig::new(srv_id.clone(), "3402000000", "127.0.0.1", 5060);
        srv_cfg.invite_timeout = Duration::from_secs(5);
        let mut srv = Gb28181ServerEngine::new(srv_cfg);
        let mut dev = Gb28181DeviceEngine::new(Gb28181DeviceConfig {
            device_id: dev_id.clone(),
            channel_id: ch_id.clone(),
            password: String::new(),
            server_id: srv_id,
            server_domain: "3402000000".to_owned(),
            expected_media_ip: "127.0.0.1".parse().unwrap(),
            local_host: "127.0.0.1".to_owned(),
            local_port: 5061,
            transport: "TCP".to_owned(),
            expires_secs: 3600,
            keepalive_interval: Duration::from_secs(30),
            manufacturer: "YAMS".to_owned(),
            model: "Cam".to_owned(),
        });
        let real_peer: SocketAddr = "127.0.0.1:5061".parse().unwrap();
        let wall = std::time::UNIX_EPOCH;
        let tcp_peer = "127.0.0.1:6061".parse().unwrap();
        srv.handle_message(
            now,
            wall,
            real_peer,
            "TCP",
            dev.build_register(None, None).unwrap(),
        )
        .unwrap();
        let (old, _) = srv
            .start_live_invite(
                now,
                &dev_id,
                &ch_id,
                "127.0.0.1",
                9000,
                GbMediaTransport::Udp,
            )
            .unwrap();
        let events = srv
            .handle_message(
                now,
                wall,
                tcp_peer,
                "TCP",
                dev.build_register(None, None).unwrap(),
            )
            .unwrap();
        assert!(events.iter().any(|e| matches!(e, Gb28181ServerEvent::MediaDialogClosed { call_id, .. } if call_id == &old.call_id)));
        let (current, _) = srv
            .start_live_invite(
                now,
                &dev_id,
                &ch_id,
                "127.0.0.1",
                9000,
                GbMediaTransport::Udp,
            )
            .unwrap();
        assert!(srv.disconnect_tcp(real_peer).is_empty());
        assert!(srv.dialog(&current.call_id).is_some());
        assert_eq!(srv.device(&dev_id).unwrap().contact_addr, tcp_peer);
        let events = srv.disconnect_tcp(tcp_peer);
        assert!(events.iter().any(|e| matches!(e, Gb28181ServerEvent::MediaDialogClosed { call_id, .. } if call_id == &current.call_id)));
        assert!(srv.device(&dev_id).is_none());
    }

    #[test]
    fn register_stops_after_rejected_digest_and_allows_single_stale_retry() {
        let srv_id = GbDeviceId::try_new("34020000002000000001").unwrap();
        let dev_id = GbDeviceId::try_new("34020000001180000001").unwrap();
        let ch_id = GbDeviceId::try_new("34020000001320000001").unwrap();
        let make_dev = || {
            Gb28181DeviceEngine::new(Gb28181DeviceConfig {
                device_id: dev_id.clone(),
                channel_id: ch_id.clone(),
                password: "wrong".to_owned(),
                server_id: srv_id.clone(),
                server_domain: "3402000000".to_owned(),
                expected_media_ip: "127.0.0.1".parse().unwrap(),
                local_host: "127.0.0.1".to_owned(),
                local_port: 5061,
                transport: "UDP".to_owned(),
                expires_secs: 3600,
                keepalive_interval: Duration::from_secs(30),
                manufacturer: "YAMS".to_owned(),
                model: "Cam".to_owned(),
            })
        };
        let challenge = |call_id: &str, cseq: u32, stale: bool| {
            let stale_attr = if stale { ", stale=true" } else { "" };
            SipMessage::response(401, "Unauthorized")
                .with_header("Call-ID", call_id)
                .with_header("CSeq", format!("{cseq} REGISTER"))
                .with_header(
                    "WWW-Authenticate",
                    format!(
                        "Digest realm=\"3402000000\", nonce=\"n{cseq}\", algorithm=MD5{stale_attr}"
                    ),
                )
        };

        let mut dev = make_dev();
        let reg1 = dev.build_register(None, None).unwrap();
        let cid = reg1.call_id().unwrap().to_owned();
        // First 401 sends Digest REGISTER.
        let evs = dev.handle_message(challenge(&cid, 1, false)).unwrap();
        assert!(matches!(evs.as_slice(), [Gb28181DeviceEvent::Send(_)]));
        // Second non-stale 401 rejects instead of looping forever.
        assert!(matches!(
            dev.handle_message(challenge(&cid, 2, false)),
            Err(SipProtoError::AuthFailed { .. })
        ));

        // Stale=true permits exactly one retry, then fails on a third 401.
        let mut dev_stale = make_dev();
        let reg_s = dev_stale.build_register(None, None).unwrap();
        let cid_s = reg_s.call_id().unwrap().to_owned();
        assert!(matches!(
            dev_stale
                .handle_message(challenge(&cid_s, 1, false))
                .unwrap()
                .as_slice(),
            [Gb28181DeviceEvent::Send(_)]
        ));
        assert!(matches!(
            dev_stale
                .handle_message(challenge(&cid_s, 2, true))
                .unwrap()
                .as_slice(),
            [Gb28181DeviceEvent::Send(_)]
        ));
        assert!(matches!(
            dev_stale.handle_message(challenge(&cid_s, 3, true)),
            Err(SipProtoError::AuthFailed { .. })
        ));

        // 403 Forbidden fails immediately.
        let mut dev_403 = make_dev();
        let reg_403 = dev_403.build_register(None, None).unwrap();
        let cid_403 = reg_403.call_id().unwrap().to_owned();
        let forbidden = SipMessage::response(403, "Forbidden")
            .with_header("Call-ID", cid_403)
            .with_header("CSeq", "1 REGISTER");
        assert!(matches!(
            dev_403.handle_message(forbidden),
            Err(SipProtoError::AuthFailed { .. })
        ));
    }

    #[test]
    fn digest_rejects_algorithm_qop_downgrade_and_uri_mismatch() {
        use crate::digest::{DigestParams, compute_digest_response};
        let now = Instant::now();
        let mut mgr = DigestChallengeManager::new(
            "3402000000",
            DigestAlgorithm::Sha256,
            Duration::from_secs(30),
        );
        let ch = SipAuthHeader::parse(&mgr.issue_challenge(now, false)).unwrap();
        let nonce = ch.nonce.as_deref().unwrap();
        let user = "34020000001320000001";
        let req_uri = "sip:34020000002000000001@3402000000";

        // Downgrade SHA-256 -> MD5 must fail even with a valid MD5 response.
        let md5_resp = compute_digest_response(DigestParams {
            algorithm: DigestAlgorithm::Md5,
            username: user,
            realm: "3402000000",
            password: "secret",
            method: "REGISTER",
            uri: req_uri,
            nonce,
            qop: Some("auth"),
            nc: Some("00000001"),
            cnonce: Some("abc"),
        })
        .unwrap();
        let algo_downgrade = SipAuthHeader::parse(&format!(
            "Digest username=\"{user}\", realm=\"3402000000\", nonce=\"{nonce}\", uri=\"{req_uri}\", response=\"{md5_resp}\", algorithm=MD5, qop=auth, nc=00000001, cnonce=\"abc\""
        ))
        .unwrap();
        assert!(matches!(
            mgr.verify(
                now,
                "REGISTER",
                req_uri,
                "",
                user,
                Some("secret"),
                &algo_downgrade
            ),
            Err(SipProtoError::AuthFailed { .. })
        ));

        // Omitting algorithm against SHA-256 challenge must fail.
        let algo_omitted = SipAuthHeader::parse(&format!(
            "Digest username=\"{user}\", realm=\"3402000000\", nonce=\"{nonce}\", uri=\"{req_uri}\", response=\"{md5_resp}\", qop=auth, nc=00000001, cnonce=\"abc\""
        ))
        .unwrap();
        assert!(matches!(
            mgr.verify(
                now,
                "REGISTER",
                req_uri,
                "",
                user,
                Some("secret"),
                &algo_omitted
            ),
            Err(SipProtoError::AuthFailed { .. })
        ));

        // Downgrade qop="auth" -> None must fail even with matching SHA-256 response.
        let no_qop_resp = compute_digest_response(DigestParams {
            algorithm: DigestAlgorithm::Sha256,
            username: user,
            realm: "3402000000",
            password: "secret",
            method: "REGISTER",
            uri: req_uri,
            nonce,
            qop: None,
            nc: None,
            cnonce: None,
        })
        .unwrap();
        let qop_downgrade = SipAuthHeader::parse(&format!(
            "Digest username=\"{user}\", realm=\"3402000000\", nonce=\"{nonce}\", uri=\"{req_uri}\", response=\"{no_qop_resp}\", algorithm=SHA-256"
        ))
        .unwrap();
        assert!(matches!(
            mgr.verify(
                now,
                "REGISTER",
                req_uri,
                "",
                user,
                Some("secret"),
                &qop_downgrade
            ),
            Err(SipProtoError::AuthFailed { .. })
        ));

        // Mismatched Digest uri vs SIP Request-URI must fail.
        let wrong_uri_hdr = build_digest_authorization(
            &ch,
            user,
            "secret",
            "REGISTER",
            "sip:attacker.example.com",
            "00000001",
            "abc",
        )
        .unwrap();
        let wrong_uri = SipAuthHeader::parse(&wrong_uri_hdr).unwrap();
        assert!(matches!(
            mgr.verify(
                now,
                "REGISTER",
                req_uri,
                "",
                user,
                Some("secret"),
                &wrong_uri
            ),
            Err(SipProtoError::AuthFailed { .. })
        ));

        // Matching algorithm, qop=auth, and Request-URI must succeed.
        let valid_hdr =
            build_digest_authorization(&ch, user, "secret", "REGISTER", req_uri, "00000001", "abc")
                .unwrap();
        let valid = SipAuthHeader::parse(&valid_hdr).unwrap();
        assert!(
            mgr.verify(now, "REGISTER", req_uri, "", user, Some("secret"), &valid)
                .is_ok()
        );
    }

    #[test]
    fn device_config_and_digest_params_redact_password_in_debug() {
        use crate::digest::DigestParams;
        let srv_id = GbDeviceId::try_new("34020000002000000001").unwrap();
        let dev_id = GbDeviceId::try_new("34020000001180000001").unwrap();
        let ch_id = GbDeviceId::try_new("34020000001320000001").unwrap();
        let cfg = Gb28181DeviceConfig {
            device_id: dev_id,
            channel_id: ch_id,
            password: "TOP_SECRET_PASSWORD_XYZ".to_owned(),
            server_id: srv_id,
            server_domain: "3402000000".to_owned(),
            expected_media_ip: "127.0.0.1".parse().unwrap(),
            local_host: "127.0.0.1".to_owned(),
            local_port: 5061,
            transport: "UDP".to_owned(),
            expires_secs: 3600,
            keepalive_interval: Duration::from_secs(30),
            manufacturer: "YAMS".to_owned(),
            model: "Cam".to_owned(),
        };
        let cfg_dbg = format!("{cfg:?}");
        assert!(!cfg_dbg.contains("TOP_SECRET_PASSWORD_XYZ"));
        assert!(cfg_dbg.contains("<redacted>"));

        let params = DigestParams {
            algorithm: DigestAlgorithm::Sha256,
            username: "u",
            realm: "r",
            password: "TOP_SECRET_PASSWORD_XYZ",
            method: "REGISTER",
            uri: "sip:r",
            nonce: "n",
            qop: Some("auth"),
            nc: Some("00000001"),
            cnonce: Some("c"),
        };
        let params_dbg = format!("{params:?}");
        assert!(!params_dbg.contains("TOP_SECRET_PASSWORD_XYZ"));
        assert!(params_dbg.contains("<redacted>"));
    }

    #[test]
    fn device_state_machine_matches_register_id_resets_nc_preserves_unregister_and_verifies_bye() {
        let srv_id = GbDeviceId::try_new("34020000002000000001").unwrap();
        let dev_id = GbDeviceId::try_new("34020000001180000001").unwrap();
        let ch_id = GbDeviceId::try_new("34020000001320000001").unwrap();
        let mut dev = Gb28181DeviceEngine::new(Gb28181DeviceConfig {
            device_id: dev_id.clone(),
            channel_id: ch_id.clone(),
            password: "pw".to_owned(),
            server_id: srv_id.clone(),
            server_domain: "3402000000".to_owned(),
            expected_media_ip: "127.0.0.1".parse().unwrap(),
            local_host: "127.0.0.1".to_owned(),
            local_port: 5061,
            transport: "UDP".to_owned(),
            expires_secs: 3600,
            keepalive_interval: Duration::from_secs(30),
            manufacturer: "YAMS".to_owned(),
            model: "Cam".to_owned(),
        });
        let reg1 = dev.build_register(None, Some(0)).unwrap();
        let call_id = reg1.call_id().unwrap().to_owned();
        let cseq1 = reg1.cseq().unwrap().number;

        // Mismatched Call-ID or CSeq 401 must be ignored without consuming register_auth_attempts.
        let wrong_call = SipMessage::response(401, "Unauthorized")
            .with_header("Call-ID", "other-call")
            .with_header("CSeq", format!("{cseq1} REGISTER"))
            .with_header(
                "WWW-Authenticate",
                "Digest realm=\"3402000000\", nonce=\"n1\", qop=\"auth\", algorithm=MD5",
            );
        assert!(dev.handle_message(wrong_call).unwrap().is_empty());

        let wrong_cseq = SipMessage::response(401, "Unauthorized")
            .with_header("Call-ID", &call_id)
            .with_header("CSeq", format!("{} REGISTER", cseq1 + 99))
            .with_header(
                "WWW-Authenticate",
                "Digest realm=\"3402000000\", nonce=\"n1\", qop=\"auth\", algorithm=MD5",
            );
        assert!(dev.handle_message(wrong_cseq).unwrap().is_empty());

        // Matching 401 preserves Expires: 0 on unregistration retry.
        let chal1 = SipMessage::response(401, "Unauthorized")
            .with_header("Call-ID", &call_id)
            .with_header("CSeq", format!("{cseq1} REGISTER"))
            .with_header(
                "WWW-Authenticate",
                "Digest realm=\"3402000000\", nonce=\"n1\", qop=\"auth\", algorithm=MD5",
            );
        let evs1 = dev.handle_message(chal1).unwrap();
        let Gb28181DeviceEvent::Send(reg2) = &evs1[0] else {
            panic!("expected retry REGISTER");
        };
        assert_eq!(reg2.expires(), Some(0));
        assert_eq!(
            reg2.authorization().unwrap().unwrap().nc.as_deref(),
            Some("00000001")
        );

        // Stale=true nonce refresh resets nc back to 00000001 and still preserves Expires: 0.
        let cseq2 = reg2.cseq().unwrap().number;
        let chal_stale = SipMessage::response(401, "Unauthorized")
            .with_header("Call-ID", &call_id)
            .with_header("CSeq", format!("{cseq2} REGISTER"))
            .with_header(
                "WWW-Authenticate",
                "Digest realm=\"3402000000\", nonce=\"n2\", qop=\"auth\", algorithm=MD5, stale=true",
            );
        let evs2 = dev.handle_message(chal_stale).unwrap();
        let Gb28181DeviceEvent::Send(reg3) = &evs2[0] else {
            panic!("expected stale retry REGISTER");
        };
        assert_eq!(reg3.expires(), Some(0));
        assert_eq!(
            reg3.authorization().unwrap().unwrap().nc.as_deref(),
            Some("00000001")
        );

        // 200 OK for Expires: 0 unregister keeps registered == false.
        let cseq3 = reg3.cseq().unwrap().number;
        let ok_unreg = SipMessage::response(200, "OK")
            .with_header("Call-ID", &call_id)
            .with_header("CSeq", format!("{cseq3} REGISTER"));
        dev.handle_message(ok_unreg).unwrap();
        assert!(!dev.is_registered());

        // Incoming BYE with mismatched Call-ID returns 481 without stopping active media.
        use sip_formats::{Gb28181Sdp, SipStartLine, SipUri};
        let sdp = Gb28181Sdp::new_live(
            ch_id.as_str(),
            "127.0.0.1",
            30_000,
            GbMediaTransport::Udp,
            "0000000001",
            false,
        );
        let invite = SipMessage::request(
            SipMethod::Invite,
            SipUri::parse(&format!("sip:{ch_id}@127.0.0.1:5061")).unwrap(),
        )
        .with_header("Via", "SIP/2.0/UDP 127.0.0.1:5060;branch=z9hG4bK-i")
        .with_header("From", "<sip:34020000002000000001@3402000000>;tag=s1")
        .with_header("To", format!("<sip:{ch_id}@3402000000>"))
        .with_header("Call-ID", "active-call-1")
        .with_header("CSeq", "1 INVITE")
        .with_body("Application/SDP", sdp.try_to_wire_string().unwrap());
        let mut wrong_host = invite.clone();
        wrong_host.body = wrong_host.body.replace("127.0.0.1", "192.0.2.7");
        let rejected = dev.handle_message(wrong_host).unwrap();
        assert!(
            matches!(rejected.as_slice(), [Gb28181DeviceEvent::Send(msg)]
            if matches!(msg.start_line, SipStartLine::Response { status_code: 488, .. }))
        );
        dev.handle_message(invite).unwrap();
        let stale_ack = SipMessage::request(
            SipMethod::Ack,
            SipUri::parse("sip:34020000001320000001@127.0.0.1:5061").unwrap(),
        )
        .with_header("Call-ID", "previous-call");
        assert!(dev.handle_message(stale_ack).unwrap().is_empty());

        let bad_bye = SipMessage::request(
            SipMethod::Bye,
            SipUri::parse(&format!("sip:{ch_id}@127.0.0.1:5061")).unwrap(),
        )
        .with_header("Via", "SIP/2.0/UDP 127.0.0.1:5060;branch=z9hG4bK-b1")
        .with_header("From", "<sip:34020000002000000001@3402000000>;tag=s1")
        .with_header("To", format!("<sip:{ch_id}@3402000000>;tag=dev-tag-1"))
        .with_header("Call-ID", "wrong-call-999")
        .with_header("CSeq", "2 BYE");
        let bye_evs = dev.handle_message(bad_bye).unwrap();
        assert!(
            !bye_evs
                .iter()
                .any(|e| matches!(e, Gb28181DeviceEvent::StopMedia { .. }))
        );
        assert!(matches!(
            &bye_evs[0],
            Gb28181DeviceEvent::Send(resp)
                if matches!(resp.start_line, SipStartLine::Response { status_code: 481, .. })
        ));

        let good_bye = SipMessage::request(
            SipMethod::Bye,
            SipUri::parse(&format!("sip:{ch_id}@127.0.0.1:5061")).unwrap(),
        )
        .with_header("Via", "SIP/2.0/UDP 127.0.0.1:5060;branch=z9hG4bK-b2")
        .with_header("From", "<sip:34020000002000000001@3402000000>;tag=s1")
        .with_header("To", format!("<sip:{ch_id}@3402000000>;tag=dev-tag-1"))
        .with_header("Call-ID", "active-call-1")
        .with_header("CSeq", "3 BYE");
        let ok_bye_evs = dev.handle_message(good_bye).unwrap();
        assert!(ok_bye_evs.iter().any(
            |e| matches!(e, Gb28181DeviceEvent::StopMedia { call_id } if call_id == "active-call-1")
        ));
    }

    #[test]
    fn gb35114_only_mode_requires_challenge_and_blocks_digest_bypass() {
        use sip_formats::{SipStartLine, SipUri};
        let now = Instant::now();
        let srv_id = GbDeviceId::try_new("34020000002000000001").unwrap();
        let dev_id = GbDeviceId::try_new("34020000001180000001").unwrap();
        let peer: SocketAddr = "127.0.0.1:5061".parse().unwrap();
        let mut cfg =
            Gb28181ServerEngineConfig::new(srv_id.clone(), "3402000000", "127.0.0.1", 5060);
        cfg.shared_password = None;
        cfg.gb35114_verifier = Some(Arc::new(TestGb35114Verifier));
        let mut srv = Gb28181ServerEngine::new(cfg);

        let reg_uri = SipUri::parse(&format!("sip:{srv_id}@3402000000")).unwrap();
        let base_reg = || {
            SipMessage::request(SipMethod::Register, reg_uri.clone())
                .with_header("Via", "SIP/2.0/UDP 127.0.0.1:5061;branch=z9hG4bK-gb1")
                .with_header("From", format!("<sip:{dev_id}@3402000000>;tag=t1"))
                .with_header("To", format!("<sip:{dev_id}@3402000000>"))
                .with_header("Call-ID", "gb35114-reg-1")
                .with_header("CSeq", "1 REGISTER")
        };

        // 1. Unauthenticated REGISTER must receive 401 with Capability challenge and never register.
        let evs = srv
            .handle_message(now, std::time::UNIX_EPOCH, peer, "UDP", base_reg())
            .unwrap();
        assert!(srv.device(&dev_id).is_none());
        let challenge_hdr = match &evs[0] {
            Gb28181ServerEvent::Send(out) => {
                assert!(matches!(
                    out.message.start_line,
                    SipStartLine::Response {
                        status_code: 401,
                        ..
                    }
                ));
                out.message.header("WWW-Authenticate").unwrap().to_owned()
            }
            other => panic!("expected 401 challenge, got {other:?}"),
        };
        assert!(challenge_hdr.starts_with("Capability "));
        let nonce = SipAuthHeader::parse(&challenge_hdr).unwrap().nonce.unwrap();

        // 2. Forged Digest with empty password must be rejected (401).
        let fake_digest = format!(
            "Digest username=\"{dev_id}\", realm=\"3402000000\", nonce=\"{nonce}\", uri=\"{reg_uri}\", response=\"0000\", algorithm=MD5, qop=auth, nc=00000001, cnonce=\"abc\""
        );
        let evs_digest = srv
            .handle_message(
                now,
                std::time::UNIX_EPOCH,
                peer,
                "UDP",
                base_reg().with_header("Authorization", fake_digest),
            )
            .unwrap();
        assert!(srv.device(&dev_id).is_none());
        assert!(matches!(
            &evs_digest[0],
            Gb28181ServerEvent::Send(out)
                if matches!(out.message.start_line, SipStartLine::Response { status_code: 401, .. })
        ));

        // 3. Invalid GB 35114 signature must return 403 and keep device unregistered.
        let bad_sig = format!("Capability algorithm=SM2, nonce=\"{nonce}\", signature=\"bad\"");
        let evs_bad = srv
            .handle_message(
                now,
                std::time::UNIX_EPOCH,
                peer,
                "UDP",
                base_reg().with_header("Authorization", bad_sig),
            )
            .unwrap();
        assert!(srv.device(&dev_id).is_none());
        assert!(matches!(
            &evs_bad[0],
            Gb28181ServerEvent::Send(out)
                if matches!(out.message.start_line, SipStartLine::Response { status_code: 403, .. })
        ));

        // 4. Valid GB 35114 signature registers device with authenticated=true and real Date header.
        let evs_ch2 = srv
            .handle_message(now, std::time::UNIX_EPOCH, peer, "UDP", base_reg())
            .unwrap();
        let ch2 = match &evs_ch2[0] {
            Gb28181ServerEvent::Send(out) => {
                out.message.header("WWW-Authenticate").unwrap().to_owned()
            }
            other => panic!("expected 401 challenge, got {other:?}"),
        };
        let nonce2 = SipAuthHeader::parse(&ch2).unwrap().nonce.unwrap();
        let good_sig =
            format!("Capability algorithm=SM2, nonce=\"{nonce2}\", signature=\"valid-sm2-sig\"");
        let evs_ok = srv
            .handle_message(
                now,
                std::time::UNIX_EPOCH,
                peer,
                "UDP",
                base_reg().with_header("Authorization", good_sig),
            )
            .unwrap();
        let dev = srv.device(&dev_id).expect("device should be registered");
        assert!(dev.authenticated);
        let date_hdr = match &evs_ok[0] {
            Gb28181ServerEvent::Send(out) => {
                assert!(matches!(
                    out.message.start_line,
                    SipStartLine::Response {
                        status_code: 200,
                        ..
                    }
                ));
                out.message.header("Date").unwrap().to_owned()
            }
            other => panic!("expected 200 OK, got {other:?}"),
        };
        assert_eq!(date_hdr, "1970-01-01T00:00:00.000");
        assert_eq!(date_hdr.len(), 23);
        assert_eq!(
            crate::server::format_gb_date_at(
                std::time::UNIX_EPOCH + std::time::Duration::from_millis(951_782_400_123)
            ),
            "2000-02-29T00:00:00.123"
        );
    }
}
