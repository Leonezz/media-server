//! Sans-I/O RFC 8489 STUN Server Validation & Binding Responder Engine.
//!
//! Wraps [`stun_proto::validation`] with [`server_utils::auth::AuthMiddleware`] adapters for
//! standalone `STUNServer` and `TurnServer`.

use std::net::SocketAddr;

use server_utils::auth::{StunAuthError, StunCredential, StunSecret};
use stun_formats::{
    attributes::rfc8489::{Fingerprint, Nonce, Realm, Username},
    error_codes::{ERROR_CODE_FORBIDDEN, ERROR_CODE_UNAUTHENTICATED},
    header::{MessageClass, TransactionId},
    message::Message,
    methods::StunMethod,
};
pub use stun_proto::validation::{
    BASE_KNOWN_REQUIRED_ATTRS, StunDatagramAction, StunDiscardReason, StunErrorKind,
    StunIntegrityParams, StunValidationError, ValidatedStunRequest, build_stun_error_rejection,
    handle_stun_binding_datagram, validate_stun_request,
};

/// Build wire-level integrity verification parameters from an [`AuthMiddleware`] [`StunSecret`].
pub fn integrity_from_secret(
    expected_username: Option<String>,
    secret: Option<StunSecret>,
) -> StunIntegrityParams {
    match secret {
        None => StunIntegrityParams::None,
        Some(StunSecret::ShortTerm { password }) => StunIntegrityParams::ShortTerm {
            expected_username,
            local_ufrag_prefix: None,
            password,
        },
        Some(StunSecret::LongTerm {
            realm,
            nonce,
            integrity_key,
        }) => StunIntegrityParams::LongTerm {
            realm,
            nonce,
            expected_username,
            integrity_key,
        },
    }
}

/// Stateless/configurable Sans-I/O STUN request validator and Binding responder.
#[derive(Debug, Clone, Default)]
pub struct StunServerEngine {
    pub integrity: StunIntegrityParams,
    pub require_fingerprint: bool,
}

impl StunServerEngine {
    pub fn new(integrity: StunIntegrityParams) -> Self {
        Self {
            integrity,
            require_fingerprint: false,
        }
    }

    pub fn with_require_fingerprint(mut self, require: bool) -> Self {
        self.require_fingerprint = require;
        self
    }

    /// Extract [`StunCredential`] (`USERNAME`, `REALM`, `NONCE`) from a decoded STUN [`Message`].
    pub fn extract_stun_credential(msg: &Message) -> StunCredential {
        let username = msg
            .get_attr::<Username>()
            .transpose()
            .ok()
            .flatten()
            .map(|u| u.0);
        let realm = msg
            .get_attr::<Realm>()
            .transpose()
            .ok()
            .flatten()
            .map(|r| r.0);
        let nonce = msg
            .get_attr::<Nonce>()
            .transpose()
            .ok()
            .flatten()
            .map(|n| n.0);
        StunCredential {
            username,
            realm,
            nonce,
        }
    }

    /// Pre-check a raw STUN packet (`decode`, `FINGERPRINT`, `MessageClass::Request`) and extract
    /// its [`StunCredential`] before invoking [`server_utils::auth::AuthMiddleware`].
    pub fn decode_request_credential(
        raw: &[u8],
        require_fingerprint: bool,
    ) -> Result<(Message, StunCredential), StunDiscardReason> {
        let msg = Message::decode(raw).map_err(|_| StunDiscardReason::Malformed)?;
        let has_fp = msg.has_attr::<Fingerprint>();
        if (has_fp || require_fingerprint) && !Message::verify_fingerprint(raw) {
            return Err(StunDiscardReason::BadFingerprint);
        }
        if msg.message_class() != MessageClass::Request {
            return Err(StunDiscardReason::NonRequest);
        }
        let cred = Self::extract_stun_credential(&msg);
        Ok((msg, cred))
    }

    /// Convert a rejected [`StunAuthError`] (`Unauthorized` or `Forbidden`) into a wire-encoded
    /// STUN Error Response (`401` with optional `REALM`/`NONCE` challenge, or `403 Forbidden`).
    pub fn build_auth_rejection(
        method: StunMethod,
        tx_id: TransactionId,
        decision: &StunAuthError,
    ) -> (StunErrorKind, Vec<u8>) {
        let (code, kind, realm_nonce) = match decision {
            StunAuthError::Forbidden => (ERROR_CODE_FORBIDDEN, StunErrorKind::Forbidden403, None),
            StunAuthError::Unauthorized | StunAuthError::Challenge { .. } => (
                ERROR_CODE_UNAUTHENTICATED,
                StunErrorKind::Unauthenticated401,
                match decision {
                    StunAuthError::Challenge { realm, nonce } => {
                        Some((realm.as_str(), nonce.as_str()))
                    }
                    _ => None,
                },
            ),
        };
        let StunValidationError::ErrorResponse {
            kind,
            response_bytes,
        } = build_stun_error_rejection(method, tx_id, code, kind, None, realm_nonce, None)
        else {
            unreachable!("build_stun_error_rejection always returns ErrorResponse");
        };
        (kind, response_bytes)
    }

    pub fn validate_request(
        raw: &[u8],
        integrity: &StunIntegrityParams,
        require_fingerprint: bool,
        extra_known_attrs: &[u16],
    ) -> Result<ValidatedStunRequest, StunValidationError> {
        validate_stun_request(raw, integrity, require_fingerprint, extra_known_attrs)
    }

    pub fn handle_binding_datagram(&self, raw: &[u8], src_addr: SocketAddr) -> StunDatagramAction {
        handle_stun_binding_datagram(raw, src_addr, &self.integrity, self.require_fingerprint)
    }

    pub fn handle_binding_with_integrity(
        &self,
        raw: &[u8],
        src_addr: SocketAddr,
        integrity: &StunIntegrityParams,
    ) -> StunDatagramAction {
        handle_stun_binding_datagram(raw, src_addr, integrity, self.require_fingerprint)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stun_formats::{
        attributes::{
            RawAttribute,
            rfc8489::{UnknownAttributes, XorMappedAddress},
        },
        builder::MessageBuilder,
    };

    #[test]
    fn test_public_binding_success_ipv4_and_ipv6() {
        let engine = StunServerEngine::default();
        for addr_str in ["198.51.100.7:54321", "[2001:db8::42]:54321"] {
            let src: SocketAddr = addr_str.parse().unwrap();
            let tx_id = TransactionId::new_random();
            let req = MessageBuilder::new()
                .binding()
                .request()
                .transaction_id(tx_id)
                .with_fingerprint()
                .build()
                .unwrap()
                .encode()
                .unwrap();

            let StunDatagramAction::Reply { bytes, error } =
                engine.handle_binding_datagram(&req, src)
            else {
                panic!("expected reply");
            };
            assert!(error.is_none());
            assert!(Message::verify_fingerprint(&bytes));
            let resp = Message::decode(&bytes).unwrap();
            assert_eq!(resp.get_attr::<XorMappedAddress>().unwrap().unwrap().0, src);
        }
    }

    #[test]
    fn test_short_term_missing_credentials_returns_400_and_unknown_attr_returns_420() {
        let policy = StunIntegrityParams::ShortTerm {
            expected_username: Some("srv:cli".into()),
            local_ufrag_prefix: Some("srv".into()),
            password: b"secretpwd123456789012345".to_vec(),
        };

        let req_no_auth = MessageBuilder::new()
            .binding()
            .request()
            .transaction_id(TransactionId::new_random())
            .with_fingerprint()
            .build()
            .unwrap()
            .encode()
            .unwrap();
        let err = StunServerEngine::validate_request(&req_no_auth, &policy, false, &[])
            .expect_err("expected 400");
        match err {
            StunValidationError::ErrorResponse { kind, .. } => {
                assert_eq!(kind, StunErrorKind::BadRequest400);
            }
            _ => panic!("expected ErrorResponse"),
        }

        let req_unknown = MessageBuilder::new()
            .binding()
            .request()
            .transaction_id(TransactionId::new_random())
            .attr(&Username("srv:cli".into()))
            .unwrap()
            .raw_attr(RawAttribute::new(0x0099, vec![1, 2, 3, 4]))
            .with_short_term_integrity("secretpwd123456789012345")
            .with_fingerprint()
            .build()
            .unwrap()
            .encode()
            .unwrap();

        let err = StunServerEngine::validate_request(&req_unknown, &policy, false, &[])
            .expect_err("expected 420");
        match err {
            StunValidationError::ErrorResponse {
                kind,
                response_bytes,
            } => {
                assert_eq!(kind, StunErrorKind::UnknownAttribute420);
                assert!(Message::verify_integrity(
                    &response_bytes,
                    b"secretpwd123456789012345"
                ));
                let decoded = Message::decode(&response_bytes).unwrap();
                assert_eq!(
                    decoded.get_attr::<UnknownAttributes>().unwrap().unwrap().0,
                    vec![0x0099]
                );
            }
            _ => panic!("expected 420 ErrorResponse"),
        }
    }
}
