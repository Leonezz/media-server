//! Sans-I/O WebRTC ICE module supporting both `IceMode::Lite` and `IceMode::Full`.

pub mod agent;
pub mod checklist;

pub use agent::{
    IceAgent, IceAgentConfig, IceCredentials, IceEvent, IcePacketOutput, IcePoll, IceRole,
    IceState, IceTransmit, SelectedPair, extract_local_ufrag, random_ice_token,
};
pub use checklist::{Checklist, ChecklistPairSummary, ChecklistSnapshot, PairState};

#[cfg(test)]
mod tests {
    use std::{
        net::{IpAddr, Ipv4Addr, SocketAddr},
        time::{Duration, Instant},
    };

    use server_utils::contracts::webrtc::IceMode;
    use stun_formats::{
        attributes::{
            RawAttribute,
            rfc8445::{IceControlled, IceControlling, Priority, UseCandidate},
            rfc8489::{ErrorCode, UnknownAttributes, Username, XorMappedAddress},
        },
        builder::MessageBuilder,
        error_codes::{
            ERROR_CODE_BAD_REQUEST, ERROR_CODE_ROLE_CONFLICT, ERROR_CODE_UNKNOWN_ATTRIBUTE,
        },
        header::{MessageClass, TransactionId},
        message::Message as StunMessage,
    };
    use stun_server::tx_pool::extract_transaction_tag;
    use webrtc_formats::sdp_extension::rfc8445::Candidate;

    use crate::transport::TransportId;

    use super::*;

    #[test]
    fn test_ice_lite_compliance_400_420_487_consent_and_zero_downtime_restart() {
        let t0 = Instant::now();
        let mut agent = IceAgent::new(
            t0,
            IceAgentConfig {
                mode: IceMode::Lite,
                consent_timeout: Duration::from_secs(30),
                ..Default::default()
            },
        );
        agent.set_remote_credentials("remUfrag".into(), "remPwd123456789012345678".into());
        let client_a: SocketAddr = "192.168.1.42:51234".parse().unwrap();
        let client_b: SocketAddr = "192.168.1.42:59999".parse().unwrap();

        // 1. Missing USERNAME/MESSAGE-INTEGRITY -> 400 Bad Request
        let req_400 = MessageBuilder::new()
            .binding()
            .request()
            .transaction_id(TransactionId::new_random())
            .with_fingerprint()
            .build()
            .unwrap()
            .encode()
            .unwrap();
        let out_400 = agent.handle_packet(t0, TransportId::UdpV4, client_a, &req_400);
        let resp_400 = StunMessage::decode(&out_400.poll.transmits[0].bytes).unwrap();
        assert_eq!(
            resp_400.get_attr::<ErrorCode>().unwrap().unwrap().code,
            ERROR_CODE_BAD_REQUEST
        );

        // 2. Unknown comprehension-required attribute 0x0077 -> 420 Unknown Attribute
        let req_420 = MessageBuilder::new()
            .binding()
            .request()
            .transaction_id(TransactionId::new_random())
            .attr(&Username(format!("{}:remUfrag", agent.local_ufrag())))
            .unwrap()
            .raw_attr(RawAttribute::new(0x0077, vec![0; 4]))
            .with_short_term_integrity(agent.local_pwd())
            .with_fingerprint()
            .build()
            .unwrap()
            .encode()
            .unwrap();
        let out_420 = agent.handle_packet(t0, TransportId::UdpV4, client_a, &req_420);
        let resp_420 = StunMessage::decode(&out_420.poll.transmits[0].bytes).unwrap();
        assert_eq!(
            resp_420.get_attr::<ErrorCode>().unwrap().unwrap().code,
            ERROR_CODE_UNKNOWN_ATTRIBUTE
        );
        assert_eq!(
            resp_420.get_attr::<UnknownAttributes>().unwrap().unwrap().0,
            vec![0x0077]
        );

        // 3. Peer sends ICE-CONTROLLED -> 487 Role Conflict
        let req_487 = MessageBuilder::new()
            .binding()
            .request()
            .transaction_id(TransactionId::new_random())
            .attr(&Username(format!("{}:remUfrag", agent.local_ufrag())))
            .unwrap()
            .attr(&IceControlled(999))
            .unwrap()
            .with_short_term_integrity(agent.local_pwd())
            .with_fingerprint()
            .build()
            .unwrap()
            .encode()
            .unwrap();
        let out_487 = agent.handle_packet(t0, TransportId::UdpV4, client_a, &req_487);
        let resp_487 = StunMessage::decode(&out_487.poll.transmits[0].bytes).unwrap();
        assert_eq!(
            resp_487.get_attr::<ErrorCode>().unwrap().unwrap().code,
            ERROR_CODE_ROLE_CONFLICT
        );

        // 4. Nominated check on client_a -> state Completed, un-nominated check from client_b does NOT hijack peer_addr!
        let req_nom = MessageBuilder::new()
            .binding()
            .request()
            .transaction_id(TransactionId::new_random())
            .attr(&Username(format!("{}:remUfrag", agent.local_ufrag())))
            .unwrap()
            .attr(&Priority(0x6e00_1eff))
            .unwrap()
            .attr(&IceControlling(12345))
            .unwrap()
            .attr(&UseCandidate)
            .unwrap()
            .with_short_term_integrity(agent.local_pwd())
            .with_fingerprint()
            .build()
            .unwrap()
            .encode()
            .unwrap();
        let out_ok = agent.handle_packet(t0, TransportId::UdpV4, client_a, &req_nom);
        let resp_ok = StunMessage::decode(&out_ok.poll.transmits[0].bytes).unwrap();
        assert_eq!(resp_ok.message_class(), MessageClass::SuccessResponse);
        assert_eq!(
            resp_ok.get_attr::<XorMappedAddress>().unwrap().unwrap().0,
            client_a
        );
        assert_eq!(agent.peer_addr(), Some(client_a));
        assert_eq!(agent.state(), IceState::Completed);

        let req_unnom_b = MessageBuilder::new()
            .binding()
            .request()
            .transaction_id(TransactionId::new_random())
            .attr(&Username(format!("{}:remUfrag", agent.local_ufrag())))
            .unwrap()
            .attr(&IceControlling(12345))
            .unwrap()
            .with_short_term_integrity(agent.local_pwd())
            .with_fingerprint()
            .build()
            .unwrap()
            .encode()
            .unwrap();
        agent.handle_packet(
            t0 + Duration::from_secs(1),
            TransportId::UdpV4,
            client_b,
            &req_unnom_b,
        );
        assert_eq!(agent.peer_addr(), Some(client_a));

        // 5. Zero-downtime ICE Restart: old ufrag still works during grace window while keeping peer_addr warm!
        let old_ufrag = agent.local_ufrag().to_owned();
        let old_pwd = agent.local_pwd().to_owned();
        let (new_creds, _) = agent.restart_ice(
            t0 + Duration::from_secs(2),
            "remUfrag2".into(),
            "remPwd2_1234567890123456".into(),
            &[],
        );
        assert_ne!(new_creds.ufrag, old_ufrag);
        assert_eq!(agent.peer_addr(), Some(client_a));

        let req_old_grace = MessageBuilder::new()
            .binding()
            .request()
            .transaction_id(TransactionId::new_random())
            .attr(&Username(format!("{}:remUfrag", old_ufrag)))
            .unwrap()
            .attr(&IceControlling(12345))
            .unwrap()
            .with_short_term_integrity(&old_pwd)
            .with_fingerprint()
            .build()
            .unwrap()
            .encode()
            .unwrap();
        let out_grace = agent.handle_packet(
            t0 + Duration::from_secs(3),
            TransportId::UdpV4,
            client_a,
            &req_old_grace,
        );
        assert_eq!(
            StunMessage::decode(&out_grace.poll.transmits[0].bytes)
                .unwrap()
                .message_class(),
            MessageClass::SuccessResponse
        );

        // 6. RFC 7675 Consent Freshness expires exactly 30s after last valid STUN Binding Request
        let poll_exp = agent.handle_timeout(t0 + Duration::from_secs(34));
        assert_eq!(agent.state(), IceState::Disconnected);
        assert_eq!(agent.peer_addr(), None);
        assert!(
            poll_exp
                .events
                .iter()
                .any(|e| matches!(e, IceEvent::ConsentExpired))
        );
    }

    #[test]
    fn test_full_to_full_sans_io_cascading_and_role_conflict_resolution() {
        let t0 = Instant::now();
        let addr_a: SocketAddr = "10.0.0.1:50000".parse().unwrap();
        let addr_b: SocketAddr = "10.0.0.2:50001".parse().unwrap();

        // Both start as Controlling (simulating a role-conflict edge case resolved via tie_breaker!)
        let mut agent_a = IceAgent::new(
            t0,
            IceAgentConfig {
                mode: IceMode::Full,
                initial_role: IceRole::Controlling,
                session_tag: 0xAAAA_0001,
                ..Default::default()
            },
        );
        let mut agent_b = IceAgent::new(
            t0,
            IceAgentConfig {
                mode: IceMode::Full,
                initial_role: IceRole::Controlling,
                session_tag: 0xBBBB_0002,
                ..Default::default()
            },
        );

        agent_a.add_local_host_candidates(&[IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))], 50000, None);
        agent_b.add_local_host_candidates(&[IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2))], 50001, None);

        agent_a.set_remote_credentials(
            agent_b.local_ufrag().to_owned(),
            agent_b.local_pwd().to_owned(),
        );
        agent_b.set_remote_credentials(
            agent_a.local_ufrag().to_owned(),
            agent_a.local_pwd().to_owned(),
        );

        let cands_a: Vec<Candidate> = agent_a.local_candidates().cloned().collect();
        let cands_b: Vec<Candidate> = agent_b.local_candidates().cloned().collect();

        let mut to_b = agent_a.add_remote_candidates(t0, &cands_b).transmits;
        let mut to_a = agent_b.add_remote_candidates(t0, &cands_a).transmits;

        // Verify session_tag is encoded into outbound TransactionId[0..4]!
        assert_eq!(extract_transaction_tag(&to_b[0].bytes), Some(0xAAAA_0001));
        assert_eq!(extract_transaction_tag(&to_a[0].bytes), Some(0xBBBB_0002));

        let mut now = t0;
        for _ in 0..8 {
            let mut next_to_b = Vec::new();
            let mut next_to_a = Vec::new();

            for pkt in to_b.drain(..) {
                let res = agent_b.handle_packet(now, TransportId::UdpV4, addr_a, &pkt.bytes);
                next_to_a.extend(res.poll.transmits);
            }
            for pkt in to_a.drain(..) {
                let res = agent_a.handle_packet(now, TransportId::UdpV4, addr_b, &pkt.bytes);
                next_to_b.extend(res.poll.transmits);
            }

            now += Duration::from_millis(55);
            next_to_b.extend(agent_a.handle_timeout(now).transmits);
            next_to_a.extend(agent_b.handle_timeout(now).transmits);

            to_b = next_to_b;
            to_a = next_to_a;

            if agent_a.state() == IceState::Completed && agent_b.state() == IceState::Completed {
                break;
            }
        }

        // Exactly one flipped to Controlled and both reached Completed with nominated pairs!
        assert_ne!(agent_a.role(), agent_b.role());
        assert_eq!(agent_a.state(), IceState::Completed);
        assert_eq!(agent_b.state(), IceState::Completed);
        assert_eq!(agent_a.peer_addr(), Some(addr_b));
        assert_eq!(agent_b.peer_addr(), Some(addr_a));
    }
}
