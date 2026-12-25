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
        fn verify_auth(&self, _device_id: &str, auth: &SipAuthHeader) -> bool {
            auth.signature.as_deref() == Some("valid-sm2-sig")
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
            let ev1 = srv.handle_message(now, peer, "UDP", r1).unwrap();
            let challenge = match &ev1[0] {
                Gb28181ServerEvent::Send(o) => o.message.clone(),
                other => panic!("expected 401 Send, got {other:?}"),
            };
            let dev_ev = dev.handle_message(challenge).unwrap();
            let r2 = match &dev_ev[0] {
                Gb28181DeviceEvent::Send(m) => m.clone(),
                other => panic!("expected auth REGISTER, got {other:?}"),
            };
            let ev2 = srv.handle_message(now, peer, "UDP", r2).unwrap();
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
            let srv_cat = srv.handle_message(now, peer, "UDP", cat_resp).unwrap();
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
            let srv_ack_ev = srv.handle_message(now, peer, "UDP", inv_ok).unwrap();
            let ack = match &srv_ack_ev[0] {
                Gb28181ServerEvent::Send(o) => o.message.clone(),
                other => panic!("expected ACK, got {other:?}"),
            };
            assert!(matches!(
                srv_ack_ev[1],
                Gb28181ServerEvent::MediaDialogEstablished { .. }
            ));
            let media_ev = dev.handle_message(ack).unwrap();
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
            mgr.verify(now, "REGISTER", "34020000001320000001", "right", &bad)
                .is_err()
        );

        let gb_ok =
            SipAuthHeader::parse("Capability algorithm=SM2, signature=\"valid-sm2-sig\"").unwrap();
        assert!(
            mgr.verify(now, "REGISTER", "34020000001320000001", "right", &gb_ok)
                .is_ok()
        );

        let gb_bad = SipAuthHeader::parse("Capability algorithm=SM2, signature=\"bad\"").unwrap();
        assert!(matches!(
            mgr.verify(now, "REGISTER", "34020000001320000001", "right", &gb_bad),
            Err(SipProtoError::Gb35114Rejected)
        ));

        // Suppress unused warning on SipMessage/SipMethod in test module scope.
        let _ = (SipMessage::response(200, "OK"), SipMethod::Register);
    }
}
