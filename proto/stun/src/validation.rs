//! Pure Sans-I/O RFC 8489 STUN request validation and Binding responder primitives.
//!
//! Shared across `stun-server`, `turn-server`, and `webrtc-proto` (`IceAgent`) without
//! coupling Layer 2 protocol engines to `server-utils`.

use std::{net::SocketAddr, sync::Arc};

use stun_formats::{
    attributes::{
        StunAttributeExt,
        rfc8489::{
            ErrorCode, Fingerprint, MessageIntegrity, Nonce, Realm, UnknownAttributes, Username,
            XorMappedAddress,
        },
    },
    builder::Signing,
    error_codes::{
        ERROR_CODE_BAD_REQUEST, ERROR_CODE_STALE_NONCE, ERROR_CODE_UNAUTHENTICATED,
        ERROR_CODE_UNKNOWN_ATTRIBUTE,
    },
    errors::StunMessageResult,
    header::MessageClass,
    message::Message,
    methods::StunMethod,
};
use yams_diagnostics::{ContextError, Diagnostic, Reason, frame};

/// Standard RFC 8489 comprehension-required attributes always understood by the base validator.
pub const BASE_KNOWN_REQUIRED_ATTRS: &[u16] = &[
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

/// Wire-level RFC 8489 §10 `MESSAGE-INTEGRITY` verification parameters for a single STUN/TURN request.
#[derive(Clone, Default)]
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

/// A local failure to construct an error response. No response bytes exist,
/// and the triggering request must not be counted as malformed.
#[derive(Debug, Clone, thiserror::Error)]
#[error("could not encode STUN rejection {status}")]
pub struct StunRejectionError {
    pub status: u16,
    #[source]
    source: Arc<ContextError>,
}

impl Diagnostic for StunRejectionError {
    fn diagnostic(&self) -> Option<Reason> {
        self.source.diagnostic()
    }
}

#[derive(Debug, Clone)]
pub enum StunValidationError {
    /// Packet must be silently dropped without sending a STUN response.
    SilentDiscard(StunDiscardReason),
    /// The intended response could not be encoded locally.
    RejectionFailed(StunRejectionError),
    /// Packet failed validation and requires sending `response_bytes` back to the sender.
    ErrorResponse {
        kind: StunErrorKind,
        response_bytes: Vec<u8>,
    },
}

/// Validated STUN request together with any signing key needed to sign responses.
#[derive(Clone)]
pub struct ValidatedStunRequest {
    pub message: Message,
    pub signing_key: Option<Vec<u8>>,
    pub username: Option<String>,
}

impl std::fmt::Debug for StunIntegrityParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::None => "None",
            Self::ShortTerm { .. } => "ShortTerm(..)",
            Self::LongTerm { .. } => "LongTerm(..)",
        })
    }
}

impl std::fmt::Debug for ValidatedStunRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ValidatedStunRequest")
            .field("message", &self.message)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub enum StunDatagramAction {
    Reply {
        bytes: Vec<u8>,
        error: Option<StunErrorKind>,
    },
    Discard(StunDiscardReason),
}

/// Validate a raw incoming STUN packet per RFC 8489 §7.3.1 / §10.1 / §10.2.
///
/// `extra_known_attrs` lets higher-layer protocols (such as ICE with `PRIORITY` /
/// `USE-CANDIDATE` or TURN with `LIFETIME` / `REQUESTED-TRANSPORT`) whitelist their
/// comprehension-required attributes before the `420 Unknown Attribute` check.
pub fn validate_stun_request(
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
                return Err(build_stun_error_rejection(
                    &msg,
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
                return Err(build_stun_error_rejection(
                    &msg,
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
                return Err(build_stun_error_rejection(
                    &msg,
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
                return Err(build_stun_error_rejection(
                    &msg,
                    ERROR_CODE_BAD_REQUEST,
                    StunErrorKind::BadRequest400,
                    None,
                    None,
                    None,
                ));
            };

            if n.0 != *nonce {
                return Err(build_stun_error_rejection(
                    &msg,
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
                return Err(build_stun_error_rejection(
                    &msg,
                    ERROR_CODE_UNAUTHENTICATED,
                    StunErrorKind::Unauthenticated401,
                    None,
                    Some((realm.as_str(), nonce.as_str())),
                    None,
                ));
            }

            if !Message::verify_integrity(raw, integrity_key) {
                return Err(build_stun_error_rejection(
                    &msg,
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
        return Err(build_stun_error_rejection(
            &msg,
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

impl StunValidationError {
    fn into_datagram(self) -> Result<StunDatagramAction, StunRejectionError> {
        match self {
            Self::SilentDiscard(reason) => Ok(StunDatagramAction::Discard(reason)),
            Self::ErrorResponse {
                kind,
                response_bytes,
            } => Ok(StunDatagramAction::Reply {
                bytes: response_bytes,
                error: Some(kind),
            }),
            Self::RejectionFailed(error) => Err(error),
        }
    }
}

/// Handle a standalone RFC 8489 STUN Binding datagram using `integrity`.
pub fn handle_stun_binding_datagram(
    raw: &[u8],
    src_addr: SocketAddr,
    integrity: &StunIntegrityParams,
    require_fingerprint: bool,
) -> Result<StunDatagramAction, StunRejectionError> {
    let validated = match validate_stun_request(raw, integrity, require_fingerprint, &[]) {
        Ok(v) => v,
        Err(error) => return error.into_datagram(),
    };

    let msg = &validated.message;
    if msg.message_method() != StunMethod::BINDING {
        return build_stun_error_rejection(
            msg,
            ERROR_CODE_BAD_REQUEST,
            StunErrorKind::BadRequest400,
            validated.signing_key.as_deref(),
            None,
            None,
        )
        .into_datagram();
    }

    Ok(
        match encode_binding_success(msg, src_addr, validated.signing_key.as_deref()) {
            Ok(bytes) => StunDatagramAction::Reply { bytes, error: None },
            Err(_) => StunDatagramAction::Discard(StunDiscardReason::Malformed),
        },
    )
}

/// Encode a Binding response to an authenticated or public Binding request.
pub fn encode_binding_success(
    request: &Message,
    src_addr: SocketAddr,
    signing_key: Option<&[u8]>,
) -> StunMessageResult<Vec<u8>> {
    Message::success_response(request)
        .attr(&XorMappedAddress(src_addr))?
        .finish(Signing::fingerprint().with_optional_integrity_key(signing_key))?
        .encode()
}

#[track_caller]
fn build_stun_error_rejection(
    request: &Message,
    code: u16,
    kind: StunErrorKind,
    signing_key: Option<&[u8]>,
    realm_nonce: Option<(&str, &str)>,
    unknown_attrs: Option<Vec<u16>>,
) -> StunValidationError {
    match encode_stun_error(request, code, signing_key, realm_nonce, unknown_attrs) {
        Ok(response_bytes) => StunValidationError::ErrorResponse {
            kind,
            response_bytes,
        },
        Err(error) => StunValidationError::RejectionFailed(error),
    }
}

/// Encode a challenge or protocol error with the request's method and transaction ID.
#[track_caller]
pub fn encode_stun_error(
    request: &Message,
    code: u16,
    signing_key: Option<&[u8]>,
    realm_nonce: Option<(&str, &str)>,
    unknown_attrs: Option<Vec<u16>>,
) -> Result<Vec<u8>, StunRejectionError> {
    let source = match encode_error_bytes(request, code, signing_key, realm_nonce, unknown_attrs) {
        Ok(bytes) => return Ok(bytes),
        Err(error) => error,
    };
    let context = frame!("stun.encode_rejection", status = code).with_reason(source.diagnostic());
    Err(StunRejectionError {
        status: code,
        source: Arc::new(ContextError::with_frame(source, context)),
    })
}

fn encode_error_bytes(
    request: &Message,
    code: u16,
    signing_key: Option<&[u8]>,
    realm_nonce: Option<(&str, &str)>,
    unknown_attrs: Option<Vec<u16>>,
) -> StunMessageResult<Vec<u8>> {
    let mut builder = Message::error_response(request).attr(&ErrorCode::new(code))?;
    if let Some((realm, nonce)) = realm_nonce {
        builder = builder
            .attr(&Realm(realm.to_owned()))?
            .attr(&Nonce(nonce.to_owned()))?;
    }
    if let Some(unknown) = unknown_attrs {
        builder = builder.attr(&UnknownAttributes(unknown))?;
    }
    builder
        .finish(Signing::fingerprint().with_optional_integrity_key(signing_key))?
        .encode()
}
