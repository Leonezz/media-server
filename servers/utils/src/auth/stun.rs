//! STUN/TURN policy chooses integrity material. Protocol engines verify packets.
use super::RequestMeta;
use std::{future::Future, pin::Pin};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StunAction {
    Bind,
    Allocate,
    Manage,
}

pub struct StunCredential {
    pub username: Option<String>,
    pub realm: Option<String>,
    pub nonce: Option<String>,
}
pub struct StunAuthRequest {
    pub meta: RequestMeta,
    pub action: StunAction,
    pub credential: StunCredential,
}
#[derive(Clone, PartialEq, Eq, thiserror::Error)]
pub enum StunAuthError {
    #[error("STUN credential provider unavailable")]
    Unavailable,
    #[error("STUN credentials required")]
    Unauthorized,
    #[error("STUN challenge required")]
    Challenge { realm: String, nonce: String },
    #[error("STUN request forbidden")]
    Forbidden,
}
impl std::fmt::Debug for StunAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}
impl StunAuthError {
    pub fn challenge(realm: impl Into<String>, nonce: impl Into<String>) -> Self {
        Self::Challenge {
            realm: realm.into(),
            nonce: nonce.into(),
        }
    }
}
/// RFC 8489 §10 cryptographic credential material returned by [`StunCredentialProvider::lookup`]
/// when STUN/TURN `MESSAGE-INTEGRITY` verification and response signing are required.
#[derive(Clone, PartialEq, Eq)]
pub enum StunSecret {
    /// RFC 8489 §10.1 short-term credential (`password` bytes).
    ShortTerm { password: Vec<u8> },
    /// RFC 8489 §10.2 long-term credential (`integrity_key = MD5(username:realm:password)`).
    LongTerm {
        realm: String,
        nonce: String,
        integrity_key: Vec<u8>,
    },
}

impl StunSecret {
    pub fn short_term(password: impl Into<Vec<u8>>) -> Self {
        Self::ShortTerm {
            password: password.into(),
        }
    }

    pub fn long_term_from_password(
        username: &str,
        realm: impl Into<String>,
        nonce: impl Into<String>,
        password: &str,
    ) -> Self {
        let realm = realm.into();
        let nonce = nonce.into();
        let input = format!("{}:{}:{}", username, realm, password);
        let integrity_key = utils::crypto::hash::md5_hash(input.as_bytes()).to_vec();
        Self::LongTerm {
            realm,
            nonce,
            integrity_key,
        }
    }
}

pub enum StunDecision {
    OpenBinding,
    Verify(StunSecret),
}

pub type StunAuthFuture<'a> =
    Pin<Box<dyn Future<Output = Result<StunDecision, StunAuthError>> + Send + 'a>>;

/// Only STUN/TURN engines can interpret the returned integrity material.
pub trait StunCredentialProvider: Send + Sync + std::fmt::Debug {
    fn lookup<'a>(&'a self, request: &'a StunAuthRequest) -> StunAuthFuture<'a>;
}
pub type SharedStunProvider = std::sync::Arc<dyn StunCredentialProvider>;

/// An explicitly public, anonymous, standalone Binding endpoint.
#[derive(Debug)]
pub struct OpenBinding;
impl StunCredentialProvider for OpenBinding {
    fn lookup<'a>(&'a self, request: &'a StunAuthRequest) -> StunAuthFuture<'a> {
        Box::pin(async move {
            if request.action == StunAction::Bind
                && request.meta.protocol == super::AuthProtocol::Stun
                && request.credential.username.is_none()
                && request.credential.realm.is_none()
                && request.credential.nonce.is_none()
            {
                Ok(StunDecision::OpenBinding)
            } else {
                Err(StunAuthError::Forbidden)
            }
        })
    }
}
