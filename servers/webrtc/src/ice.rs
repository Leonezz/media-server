//! ICE-Lite agent (RFC 8445) built directly on `formats/stun`.

use std::net::SocketAddr;

use rand::Rng;
use stun_formats::{
    attributes::{
        rfc8445::{IceControlled, UseCandidate},
        rfc8489::{ErrorCode, Fingerprint, Username, XorMappedAddress},
    },
    builder::MessageBuilder,
    error_codes::{ERROR_CODE_ROLE_CONFLICT, ERROR_CODE_UNAUTHENTICATED},
    header::MessageClass,
    message::Message as StunMessage,
    methods::StunMethod,
};

use crate::errors::{WebRtcServerError, WebRtcServerResult};

/// Generate a random alphanumeric ICE credential string (ufrag or pwd).
pub fn random_ice_token(len: usize) -> String {
    const CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut rng = rand::rng();
    (0..len)
        .map(|_| CHARSET[rng.random_range(0..CHARSET.len())] as char)
        .collect()
}

/// Extract the `<local_ufrag>` prefix from a STUN `USERNAME` attribute (`<local>:<remote>`).
pub fn extract_local_ufrag(raw_stun: &[u8]) -> Option<String> {
    let msg = StunMessage::decode(raw_stun).ok()?;
    let username = msg.get_attr::<Username>()?.ok()?;
    let local = username.0.split(':').next()?;
    if local.is_empty() {
        None
    } else {
        Some(local.to_string())
    }
}

/// Per-session ICE-Lite state.
#[derive(Debug, Clone)]
pub struct IceLiteAgent {
    pub local_ufrag: String,
    pub local_pwd: String,
    pub remote_ufrag: String,
    pub remote_pwd: String,
    pub peer_addr: Option<SocketAddr>,
    pub last_auth_failed: bool,
}

impl IceLiteAgent {
    pub fn new(remote_ufrag: String, remote_pwd: String) -> Self {
        Self {
            local_ufrag: random_ice_token(8),
            local_pwd: random_ice_token(24),
            remote_ufrag,
            remote_pwd,
            peer_addr: None,
            last_auth_failed: false,
        }
    }

    /// Expected `USERNAME` attribute value in incoming client Binding Requests (`local:remote`).
    pub fn expected_username(&self) -> String {
        format!("{}:{}", self.local_ufrag, self.remote_ufrag)
    }

    /// Handle an incoming STUN datagram from `src_addr` and return an optional STUN response.
    pub fn handle_stun_packet(
        &mut self,
        raw: &[u8],
        src_addr: SocketAddr,
    ) -> WebRtcServerResult<Option<Vec<u8>>> {
        self.last_auth_failed = false;
        let msg = StunMessage::decode(raw)?;
        // Verify inbound FINGERPRINT if present (RFC 8445 §7.3 / RFC 8489 §14.7)
        if msg.has_attr::<Fingerprint>() && !StunMessage::verify_fingerprint(raw) {
            tracing::warn!(
                src = %src_addr,
                "ICE-Lite STUN FINGERPRINT verification failed; discarding packet"
            );
            return Ok(None);
        }
        if msg.message_method() != StunMethod::BINDING {
            return Ok(None);
        }
        if msg.message_class() != MessageClass::Request {
            return Ok(None);
        }

        // Verify USERNAME matches `<local_ufrag>:<remote_ufrag>` (if remote_ufrag is known)
        let parsed_username = msg.get_attr::<Username>().transpose()?;
        let username_ok = match &parsed_username {
            Some(u) => {
                if self.remote_ufrag.is_empty() {
                    u.0.starts_with(&self.local_ufrag)
                } else {
                    u.0 == self.expected_username()
                }
            }
            None => false,
        };

        // Verify MESSAGE-INTEGRITY with local_pwd (short-term credential per RFC 8445 §7.3)
        let integrity_ok = StunMessage::verify_integrity(raw, self.local_pwd.as_bytes());
        if !username_ok || !integrity_ok {
            self.last_auth_failed = true;
            tracing::warn!(
                src = %src_addr,
                expected_username = %self.expected_username(),
                got_username = ?parsed_username.as_ref().map(|u| &u.0),
                username_ok,
                integrity_ok,
                "ICE-Lite STUN authentication failed"
            );
            let err_resp = MessageBuilder::new()
                .binding()
                .error()
                .transaction_id(*msg.transaction_id())
                .attr(&ErrorCode::new(ERROR_CODE_UNAUTHENTICATED))?
                .with_fingerprint()
                .build()?
                .encode()?;
            return Ok(Some(err_resp));
        }

        // ICE-Lite is always CONTROLLED; reject peer ICE-CONTROLLED with 487 Role Conflict (RFC 8445 §7.3.1.1)
        if msg.has_attr::<IceControlled>() {
            tracing::warn!(
                src = %src_addr,
                "ICE-Lite received ICE-CONTROLLED attribute; replying 487 Role Conflict"
            );
            let err_resp = MessageBuilder::new()
                .binding()
                .error()
                .transaction_id(*msg.transaction_id())
                .attr(&ErrorCode::new(ERROR_CODE_ROLE_CONFLICT))?
                .with_short_term_integrity(&self.local_pwd)
                .with_fingerprint()
                .build()?
                .encode()
                .map_err(WebRtcServerError::Stun)?;
            return Ok(Some(err_resp));
        }

        // Update bound peer address on initial binding or when nominated via USE-CANDIDATE (RFC 8445 §7.3.1.5)
        let nominated = msg.has_attr::<UseCandidate>();
        if self.peer_addr.is_none() || (nominated && self.peer_addr != Some(src_addr)) {
            tracing::info!(
                nominated,
                "ICE-Lite peer address updated: {:?} -> {}",
                self.peer_addr,
                src_addr
            );
            self.peer_addr = Some(src_addr);
        }

        let resp = MessageBuilder::new()
            .binding()
            .success()
            .transaction_id(*msg.transaction_id())
            .attr(&XorMappedAddress(src_addr))?
            .with_short_term_integrity(&self.local_pwd)
            .with_fingerprint()
            .build()?
            .encode()
            .map_err(WebRtcServerError::Stun)?;

        Ok(Some(resp))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stun_formats::{
        attributes::rfc8445::{IceControlling, Priority, UseCandidate},
        header::TransactionId,
    };

    #[test]
    fn test_ice_lite_binding_request_and_response() {
        let mut agent = IceLiteAgent::new("remUfrag".into(), "remPwd123456789012345678".into());
        let tx_id = TransactionId::new_random();
        let client_addr: SocketAddr = "192.168.1.42:51234".parse().unwrap();

        let req = MessageBuilder::new()
            .binding()
            .request()
            .transaction_id(tx_id)
            .attr(&Username(agent.expected_username()))
            .unwrap()
            .attr(&Priority(0x6e00_1eff))
            .unwrap()
            .attr(&IceControlling(0x1122_3344_5566_7788))
            .unwrap()
            .attr(&UseCandidate)
            .unwrap()
            .with_short_term_integrity(&agent.local_pwd)
            .with_fingerprint()
            .build()
            .unwrap()
            .encode()
            .unwrap();

        assert_eq!(
            extract_local_ufrag(&req).as_deref(),
            Some(agent.local_ufrag.as_str())
        );

        let resp_bytes = agent
            .handle_stun_packet(&req, client_addr)
            .unwrap()
            .expect("expected binding success response");
        assert_eq!(agent.peer_addr, Some(client_addr));

        assert!(StunMessage::verify_fingerprint(&resp_bytes));
        assert!(StunMessage::verify_integrity(
            &resp_bytes,
            agent.local_pwd.as_bytes()
        ));

        let resp = StunMessage::decode(&resp_bytes).unwrap();
        assert_eq!(resp.message_class(), MessageClass::SuccessResponse);
        assert_eq!(resp.transaction_id(), &tx_id);
        assert_eq!(
            resp.get_attr::<XorMappedAddress>().unwrap().unwrap().0,
            client_addr
        );
    }

    #[test]
    fn test_ice_lite_discards_corrupted_fingerprint() {
        let mut agent = IceLiteAgent::new("remUfrag".into(), "remPwd123456789012345678".into());
        let client_addr: SocketAddr = "192.168.1.42:51234".parse().unwrap();

        let mut req = MessageBuilder::new()
            .binding()
            .request()
            .transaction_id(TransactionId::new_random())
            .attr(&Username(agent.expected_username()))
            .unwrap()
            .with_short_term_integrity(&agent.local_pwd)
            .with_fingerprint()
            .build()
            .unwrap()
            .encode()
            .unwrap();

        // Corrupt last byte of FINGERPRINT value
        let last = req.len() - 1;
        req[last] ^= 0xff;

        let resp = agent.handle_stun_packet(&req, client_addr).unwrap();
        assert!(resp.is_none());
        assert_eq!(agent.peer_addr, None);
    }

    #[test]
    fn test_ice_lite_returns_487_role_conflict_on_ice_controlled() {
        let mut agent = IceLiteAgent::new("remUfrag".into(), "remPwd123456789012345678".into());
        let tx_id = TransactionId::new_random();
        let client_addr: SocketAddr = "192.168.1.42:51234".parse().unwrap();

        let req = MessageBuilder::new()
            .binding()
            .request()
            .transaction_id(tx_id)
            .attr(&Username(agent.expected_username()))
            .unwrap()
            .attr(&IceControlled(0x1122_3344_5566_7788))
            .unwrap()
            .with_short_term_integrity(&agent.local_pwd)
            .with_fingerprint()
            .build()
            .unwrap()
            .encode()
            .unwrap();

        let resp_bytes = agent
            .handle_stun_packet(&req, client_addr)
            .unwrap()
            .expect("expected 487 role conflict error response");
        assert_eq!(agent.peer_addr, None);
        assert!(StunMessage::verify_fingerprint(&resp_bytes));
        assert!(StunMessage::verify_integrity(
            &resp_bytes,
            agent.local_pwd.as_bytes()
        ));

        let resp = StunMessage::decode(&resp_bytes).unwrap();
        assert_eq!(resp.message_class(), MessageClass::ErrorResponse);
        assert_eq!(resp.transaction_id(), &tx_id);
        let err_code = resp.get_attr::<ErrorCode>().unwrap().unwrap();
        assert_eq!(err_code.code, ERROR_CODE_ROLE_CONFLICT);
    }
}
