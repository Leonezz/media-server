//! Sans-I/O RFC 8489 STUN Server Validation & Binding Responder Engine.
//!
//! Wraps [`stun_proto::validation`] with [`server_utils::auth::StunCredentialProvider`] adapters for
//! standalone `STUNServer` and `TurnServer`.

use std::net::SocketAddr;

use server_utils::auth::{StunAuthError, StunCredential, StunSecret};
use stun_formats::{
    attributes::{
        StunAttributeExt,
        rfc8489::{Fingerprint, Nonce, Realm, Username},
    },
    error_codes::{ERROR_CODE_FORBIDDEN, ERROR_CODE_UNAUTHENTICATED},
    header::MessageClass,
    message::Message,
};
pub use stun_proto::validation::{
    BASE_KNOWN_REQUIRED_ATTRS, StunDatagramAction, StunDiscardReason, StunErrorKind,
    StunIntegrityParams, StunValidationError, ValidatedStunRequest, handle_stun_binding_datagram,
    validate_stun_request,
};

use yams_diagnostics::{Diagnostic, ResultExt, frame, reason};

use crate::errors::{StunAuthFailure, StunRequestError};

#[track_caller]
fn credential_field<A: StunAttributeExt>(
    msg: &Message,
    field: &'static str,
) -> Result<Option<A>, StunRequestError> {
    msg.get_attr::<A>()
        .transpose()
        .ctx(StunRequestError::Credential, |e| {
            frame!("stun.credential", field, attribute = A::ATTR_TYPE).with_reason(e.diagnostic())
        })
}

/// Build wire-level integrity verification parameters from an [`StunCredentialProvider`] [`StunSecret`].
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
    pub fn extract_stun_credential(msg: &Message) -> Result<StunCredential, StunRequestError> {
        Ok(StunCredential {
            username: credential_field::<Username>(msg, "username")?.map(|u| u.0),
            realm: credential_field::<Realm>(msg, "realm")?.map(|r| r.0),
            nonce: credential_field::<Nonce>(msg, "nonce")?.map(|n| n.0),
        })
    }

    /// Pre-check a raw STUN packet (`decode`, `FINGERPRINT`, `MessageClass::Request`) and extract
    /// its [`StunCredential`] before invoking [`server_utils::auth::StunCredentialProvider`].
    pub fn decode_request_credential(
        raw: &[u8],
        require_fingerprint: bool,
    ) -> Result<(Message, StunCredential), StunRequestError> {
        let msg = Message::decode(raw).ctx(StunRequestError::Decode, |e| {
            frame!("stun.decode_request", bytes = raw.len()).with_reason(e.diagnostic())
        })?;
        let has_fp = msg.has_attr::<Fingerprint>();
        if (has_fp || require_fingerprint) && !Message::verify_fingerprint(raw) {
            return Err(StunRequestError::BadFingerprint);
        }
        if msg.message_class() != MessageClass::Request {
            return Err(StunRequestError::NonRequest);
        }
        let cred = Self::extract_stun_credential(&msg)?;
        Ok((msg, cred))
    }

    /// Convert a rejected [`StunAuthError`] (`Unauthorized` or `Forbidden`) into a wire-encoded
    /// STUN Error Response (`401` with optional `REALM`/`NONCE` challenge, or `403 Forbidden`).
    pub fn build_auth_rejection(
        request: &Message,
        decision: StunAuthError,
    ) -> Result<(StunErrorKind, Vec<u8>), StunAuthFailure> {
        let (code, kind, realm_nonce) = match &decision {
            StunAuthError::Unavailable => {
                return Err(decision).ctx(StunAuthFailure::Unavailable, |_| {
                    frame!("stun.lookup").with_reason(reason!("stun.provider_unavailable"))
                });
            }
            StunAuthError::Forbidden => (ERROR_CODE_FORBIDDEN, StunErrorKind::Forbidden403, None),
            StunAuthError::Unauthorized => (
                ERROR_CODE_UNAUTHENTICATED,
                StunErrorKind::Unauthenticated401,
                None,
            ),
            StunAuthError::Challenge { realm, nonce } => (
                ERROR_CODE_UNAUTHENTICATED,
                StunErrorKind::Unauthenticated401,
                Some((realm.as_str(), nonce.as_str())),
            ),
        };
        let bytes =
            stun_proto::validation::encode_stun_error(request, code, None, realm_nonce, None)
                .ctx(StunAuthFailure::Rejection, |e| {
                    frame!("stun.encode_rejection", status = code).with_reason(e.diagnostic())
                })?;
        Ok((kind, bytes))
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
        attributes::rfc8489::{UnknownAttributes, XorMappedAddress},
        builder::Signing,
        header::TransactionId,
        methods::StunMethod,
    };

    struct UnknownRequired;
    impl StunAttributeExt for UnknownRequired {
        const ATTR_TYPE: u16 = 0x0099;
        fn encode_value(
            &self,
            _: &TransactionId,
        ) -> stun_formats::errors::StunMessageResult<Vec<u8>> {
            Ok(vec![0; 4])
        }
        fn decode_value(
            _: &[u8],
            _: &TransactionId,
        ) -> stun_formats::errors::StunMessageResult<Self> {
            Ok(Self)
        }
    }

    #[test]
    fn test_public_binding_success_ipv4_and_ipv6() {
        let engine = StunServerEngine::default();
        for addr_str in ["198.51.100.7:54321", "[2001:db8::42]:54321"] {
            let src: SocketAddr = addr_str.parse().unwrap();
            let tx_id = TransactionId::new_random();
            let req = Message::request(StunMethod::BINDING, tx_id)
                .finish(Signing::fingerprint())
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

        let req_no_auth = Message::request(StunMethod::BINDING, TransactionId::new_random())
            .finish(Signing::fingerprint())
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

        let req_unknown = Message::request(StunMethod::BINDING, TransactionId::new_random())
            .attr(&Username("srv:cli".into()))
            .unwrap()
            .attr(&UnknownRequired)
            .unwrap()
            .finish(Signing::fingerprint().with_short_term_integrity("secretpwd123456789012345"))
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
