//! Sans-I/O RFC 8489 STUN Server Validation & Binding Responder Engine.
//!
//! Shared across standalone `STUNServer`, `TurnServer`, and WebRTC `IceAgent`
//! (both `Lite` and `Full` modes) so RFC 8489 §7.3.1 / §10.1 / §10.2 validation
//! (`FINGERPRINT`, `400`, `401`, `403`, `420`, `438`, `XOR-MAPPED-ADDRESS`) is implemented once,
//! while authorization policy is delegated to [`server_utils::auth::AuthMiddleware`].

use std::net::SocketAddr;

use server_utils::auth::{AuthCredential, AuthDecision, StunSecret};
use stun_formats::{
    attributes::{
        StunAttributeExt,
        rfc8489::{
            ErrorCode, Fingerprint, MessageIntegrity, Nonce, Realm, UnknownAttributes, Username,
            XorMappedAddress,
        },
    },
    builder::MessageBuilder,
    error_codes::{
        ERROR_CODE_BAD_REQUEST, ERROR_CODE_FORBIDDEN, ERROR_CODE_STALE_NONCE,
        ERROR_CODE_UNAUTHENTICATED, ERROR_CODE_UNKNOWN_ATTRIBUTE,
    },
    header::{MessageClass, TransactionId},
    message::Message,
    methods::StunMethod,
};

/// Standard RFC 8489 comprehension-required attributes always understood by the base engine.
const BASE_KNOWN_REQUIRED_ATTRS: &[u16] = &[
    Username::ATTR_TYPE,
    MessageIntegrity::ATTR_TYPE,
    Realm::ATTR_TYPE,
    Nonce::ATTR_TYPE,
    XorMappedAddress::ATTR_TYPE,
    ErrorCode::ATTR_TYPE,
    UnknownAttributes::ATTR_TYPE,
    0x001C, // MESSAGE-INTEGRITY-SHA256
    0x001D, // PASSWORD-ALGORITHM
    0x001E, // USERHASH
];

/// Wire-level RFC 8489 §10 `MESSAGE-INTEGRITY` verification parameters for a single
/// STUN/TURN request, resolved from ICE session credentials or [`server_utils::auth::AuthMiddleware`].
#[derive(Debug, Clone, Default)]
pub enum StunIntegrityParams {
    /// Unauthenticated public RFC 8489 Binding request.
    #[default]
    None,
    /// RFC 8489 §10.1 short-term credential (used by RFC 8445 ICE or short-term STUN).
    ShortTerm {
        /// Exact `USERNAME` expected (e.g. `<local_ufrag>:<remote_ufrag>`), or `None`
        /// to match only `local_ufrag_prefix` when remote ufrag is not yet known.
        expected_username: Option<String>,
        local_ufrag_prefix: Option<String>,
        password: Vec<u8>,
    },
    /// RFC 8489 §10.2 long-term credential (`integrity_key = MD5(username:realm:password)`).
    LongTerm {
        realm: String,
        nonce: String,
        expected_username: Option<String>,
        integrity_key: Vec<u8>,
    },
}

impl StunIntegrityParams {
    /// Build wire-level integrity verification parameters from an [`AuthMiddleware`] [`StunSecret`].
    pub fn from_secret(expected_username: Option<String>, secret: Option<StunSecret>) -> Self {
        match secret {
            None => Self::None,
            Some(StunSecret::ShortTerm { password }) => Self::ShortTerm {
                expected_username,
                local_ufrag_prefix: None,
                password,
            },
            Some(StunSecret::LongTerm {
                realm,
                nonce,
                integrity_key,
            }) => Self::LongTerm {
                realm,
                nonce,
                expected_username,
                integrity_key,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StunDiscardReason {
    Malformed,
    BadFingerprint,
    NonRequest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StunErrorKind {
    BadRequest400,
    Unauthenticated401,
    Forbidden403,
    UnknownAttribute420,
    StaleNonce438,
}

#[derive(Debug, Clone)]
pub enum StunValidationError {
    /// Packet must be silently dropped without sending a STUN response.
    SilentDiscard(StunDiscardReason),
    /// Packet failed validation and requires sending `response_bytes` back to the sender.
    ErrorResponse {
        kind: StunErrorKind,
        response_bytes: Vec<u8>,
    },
}

/// Validated STUN request together with any signing key needed to sign responses.
#[derive(Debug, Clone)]
pub struct ValidatedStunRequest {
    pub message: Message,
    pub signing_key: Option<Vec<u8>>,
    pub username: Option<String>,
}

#[derive(Debug, Clone)]
pub enum StunDatagramAction {
    Reply {
        bytes: Vec<u8>,
        error: Option<StunErrorKind>,
    },
    Discard(StunDiscardReason),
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

    /// Extract [`AuthCredential::Stun`] (`USERNAME`, `REALM`, `NONCE`) from a decoded STUN [`Message`].
    pub fn extract_stun_credential(msg: &Message) -> AuthCredential {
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
        AuthCredential::Stun {
            username,
            realm,
            nonce,
        }
    }

    /// Pre-check a raw STUN packet (`decode`, `FINGERPRINT`, `MessageClass::Request`) and extract
    /// its [`AuthCredential::Stun`] before invoking [`server_utils::auth::AuthMiddleware`].
    pub fn decode_request_credential(
        raw: &[u8],
        require_fingerprint: bool,
    ) -> Result<(Message, AuthCredential), StunDiscardReason> {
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

    /// Convert a rejected [`AuthDecision`] (`Unauthorized` or `Forbidden`) into a wire-encoded
    /// STUN Error Response (`401` with optional `REALM`/`NONCE` challenge, or `403 Forbidden`).
    pub fn build_auth_rejection(
        method: StunMethod,
        tx_id: TransactionId,
        decision: &AuthDecision,
    ) -> (StunErrorKind, Vec<u8>) {
        let (code, kind, realm_nonce) = match decision {
            AuthDecision::Forbidden { .. } => {
                (ERROR_CODE_FORBIDDEN, StunErrorKind::Forbidden403, None)
            }
            AuthDecision::Unauthorized { .. } | AuthDecision::Allow => (
                ERROR_CODE_UNAUTHENTICATED,
                StunErrorKind::Unauthenticated401,
                decision.stun_realm_nonce(),
            ),
        };
        let StunValidationError::ErrorResponse {
            kind,
            response_bytes,
        } = build_error_rejection(method, tx_id, code, kind, None, realm_nonce, None)
        else {
            unreachable!("build_error_rejection always returns ErrorResponse");
        };
        (kind, response_bytes)
    }

    /// Validate a raw incoming STUN packet per RFC 8489 §7.3.1 / §10.1 / §10.2.
    ///
    /// `extra_known_attrs` lets higher-layer protocols (such as ICE with `PRIORITY` /
    /// `USE-CANDIDATE` or TURN with `LIFETIME` / `REQUESTED-TRANSPORT`) whitelist their
    /// comprehension-required attributes before the `420 Unknown Attribute` check.
    pub fn validate_request(
        raw: &[u8],
        integrity: &StunIntegrityParams,
        require_fingerprint: bool,
        extra_known_attrs: &[u16],
    ) -> Result<ValidatedStunRequest, StunValidationError> {
        let msg = Message::decode(raw)
            .map_err(|_| StunValidationError::SilentDiscard(StunDiscardReason::Malformed))?;

        let has_fp = msg.has_attr::<Fingerprint>();
        if (has_fp || require_fingerprint) && !Message::verify_fingerprint(raw) {
            return Err(StunValidationError::SilentDiscard(
                StunDiscardReason::BadFingerprint,
            ));
        }

        if msg.message_class() != MessageClass::Request {
            return Err(StunValidationError::SilentDiscard(
                StunDiscardReason::NonRequest,
            ));
        }

        let tx_id = *msg.transaction_id();
        let method = msg.message_method();

        // Step 1: Credential authentication (RFC 8489 §10.1.2 / §10.2.2)
        let (signing_key, parsed_user) = match integrity {
            StunIntegrityParams::None => {
                let opt_user = msg
                    .get_attr::<Username>()
                    .transpose()
                    .ok()
                    .flatten()
                    .map(|u| u.0);
                (None, opt_user)
            }
            StunIntegrityParams::ShortTerm {
                expected_username,
                local_ufrag_prefix,
                password,
            } => {
                let has_mi = msg.has_attr::<MessageIntegrity>();
                let user_attr = msg
                    .get_attr::<Username>()
                    .transpose()
                    .ok()
                    .flatten()
                    .map(|u| u.0);

                // RFC 8489 §10.1.2: missing MESSAGE-INTEGRITY or missing USERNAME -> 400 Bad Request
                if !has_mi || user_attr.is_none() {
                    return Err(build_error_rejection(
                        method,
                        tx_id,
                        ERROR_CODE_BAD_REQUEST,
                        StunErrorKind::BadRequest400,
                        None,
                        None,
                        None,
                    ));
                }

                let uname = user_attr.unwrap();
                let username_ok = if let Some(exact) = expected_username {
                    &uname == exact
                } else if let Some(prefix) = local_ufrag_prefix {
                    uname
                        .split(':')
                        .next()
                        .is_some_and(|local| local == prefix.as_str())
                } else {
                    true
                };

                let integrity_ok = Message::verify_integrity(raw, password);
                if !username_ok || !integrity_ok {
                    return Err(build_error_rejection(
                        method,
                        tx_id,
                        ERROR_CODE_UNAUTHENTICATED,
                        StunErrorKind::Unauthenticated401,
                        None,
                        None,
                        None,
                    ));
                }
                (Some(password.clone()), Some(uname))
            }
            StunIntegrityParams::LongTerm {
                realm,
                nonce,
                expected_username,
                integrity_key,
            } => {
                let has_mi = msg.has_attr::<MessageIntegrity>();
                if !has_mi {
                    return Err(build_error_rejection(
                        method,
                        tx_id,
                        ERROR_CODE_UNAUTHENTICATED,
                        StunErrorKind::Unauthenticated401,
                        None,
                        Some((realm.as_str(), nonce.as_str())),
                        None,
                    ));
                }

                let uname = msg.get_attr::<Username>().transpose().ok().flatten();
                let req_realm = msg.get_attr::<Realm>().transpose().ok().flatten();
                let req_nonce = msg.get_attr::<Nonce>().transpose().ok().flatten();

                let (Some(u), Some(_r), Some(n)) = (uname, req_realm, req_nonce) else {
                    return Err(build_error_rejection(
                        method,
                        tx_id,
                        ERROR_CODE_BAD_REQUEST,
                        StunErrorKind::BadRequest400,
                        None,
                        None,
                        None,
                    ));
                };

                if n.0 != *nonce {
                    return Err(build_error_rejection(
                        method,
                        tx_id,
                        ERROR_CODE_STALE_NONCE,
                        StunErrorKind::StaleNonce438,
                        None,
                        Some((realm.as_str(), nonce.as_str())),
                        None,
                    ));
                }

                if let Some(expected) = expected_username
                    && &u.0 != expected
                {
                    return Err(build_error_rejection(
                        method,
                        tx_id,
                        ERROR_CODE_UNAUTHENTICATED,
                        StunErrorKind::Unauthenticated401,
                        None,
                        Some((realm.as_str(), nonce.as_str())),
                        None,
                    ));
                }

                if !Message::verify_integrity(raw, integrity_key) {
                    return Err(build_error_rejection(
                        method,
                        tx_id,
                        ERROR_CODE_UNAUTHENTICATED,
                        StunErrorKind::Unauthenticated401,
                        None,
                        Some((realm.as_str(), nonce.as_str())),
                        None,
                    ));
                }
                (Some(integrity_key.clone()), Some(u.0))
            }
        };

        // Step 2: Unknown comprehension-required attributes check (RFC 8489 §7.3.1)
        let unknown: Vec<u16> = msg
            .attributes()
            .iter()
            .filter(|a| {
                a.is_comprehension_required()
                    && !BASE_KNOWN_REQUIRED_ATTRS.contains(&a.attr_type)
                    && !extra_known_attrs.contains(&a.attr_type)
            })
            .map(|a| a.attr_type)
            .collect();

        if !unknown.is_empty() {
            return Err(build_error_rejection(
                method,
                tx_id,
                ERROR_CODE_UNKNOWN_ATTRIBUTE,
                StunErrorKind::UnknownAttribute420,
                signing_key.as_deref(),
                None,
                Some(unknown),
            ));
        }

        Ok(ValidatedStunRequest {
            message: msg,
            signing_key,
            username: parsed_user,
        })
    }

    /// Handle a standalone RFC 8489 STUN Binding datagram from `src_addr` using `self.integrity`.
    pub fn handle_binding_datagram(&self, raw: &[u8], src_addr: SocketAddr) -> StunDatagramAction {
        self.handle_binding_with_integrity(raw, src_addr, &self.integrity)
    }

    /// Handle a standalone RFC 8489 STUN Binding datagram using per-request `integrity` parameters.
    pub fn handle_binding_with_integrity(
        &self,
        raw: &[u8],
        src_addr: SocketAddr,
        integrity: &StunIntegrityParams,
    ) -> StunDatagramAction {
        let validated = match Self::validate_request(raw, integrity, self.require_fingerprint, &[])
        {
            Ok(v) => v,
            Err(StunValidationError::SilentDiscard(reason)) => {
                return StunDatagramAction::Discard(reason);
            }
            Err(StunValidationError::ErrorResponse {
                kind,
                response_bytes,
            }) => {
                return StunDatagramAction::Reply {
                    bytes: response_bytes,
                    error: Some(kind),
                };
            }
        };

        let msg = &validated.message;
        if msg.message_method() != StunMethod::BINDING {
            let err = build_error_rejection(
                msg.message_method(),
                *msg.transaction_id(),
                ERROR_CODE_BAD_REQUEST,
                StunErrorKind::BadRequest400,
                validated.signing_key.as_deref(),
                None,
                None,
            );
            if let StunValidationError::ErrorResponse {
                kind,
                response_bytes,
            } = err
            {
                return StunDatagramAction::Reply {
                    bytes: response_bytes,
                    error: Some(kind),
                };
            }
            return StunDatagramAction::Discard(StunDiscardReason::Malformed);
        }

        let mut builder = MessageBuilder::new()
            .binding()
            .success()
            .transaction_id(*msg.transaction_id())
            .attr(&XorMappedAddress(src_addr))
            .expect("encode XorMappedAddress");
        if let Some(ref key) = validated.signing_key {
            builder = builder.with_integrity_key(key.clone());
        }
        let bytes = builder
            .with_fingerprint()
            .build()
            .expect("build STUN Binding Success")
            .encode()
            .expect("encode STUN Binding Success");

        StunDatagramAction::Reply { bytes, error: None }
    }
}

fn build_error_rejection(
    method: StunMethod,
    tx_id: TransactionId,
    code: u16,
    kind: StunErrorKind,
    signing_key: Option<&[u8]>,
    realm_nonce: Option<(&str, &str)>,
    unknown_attrs: Option<Vec<u16>>,
) -> StunValidationError {
    let mut builder = MessageBuilder::new()
        .method(method)
        .error()
        .transaction_id(tx_id)
        .attr(&ErrorCode::new(code))
        .expect("encode ErrorCode");

    if let Some((realm, nonce)) = realm_nonce {
        builder = builder
            .attr(&Realm(realm.to_owned()))
            .expect("encode Realm")
            .attr(&Nonce(nonce.to_owned()))
            .expect("encode Nonce");
    }

    if let Some(unknown) = unknown_attrs {
        builder = builder
            .attr(&UnknownAttributes(unknown))
            .expect("encode UnknownAttributes");
    }

    if let Some(key) = signing_key {
        builder = builder.with_integrity_key(key.to_vec());
    }

    let response_bytes = builder
        .with_fingerprint()
        .build()
        .expect("build STUN Error Response")
        .encode()
        .expect("encode STUN Error Response");

    StunValidationError::ErrorResponse {
        kind,
        response_bytes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stun_formats::attributes::RawAttribute;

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

        // 1. Missing USERNAME / MESSAGE-INTEGRITY -> 400 Bad Request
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

        // 2. Authenticated request with unknown comprehension-required attr 0x0099 -> 420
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
