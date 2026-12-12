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
#[derive(Clone, PartialEq, Eq)]
pub enum StunAuthError {
    Unauthorized,
    Challenge { realm: String, nonce: String },
    Forbidden,
}
impl StunAuthError {
    pub fn challenge(realm: impl Into<String>, nonce: impl Into<String>) -> Self {
        Self::Challenge {
            realm: realm.into(),
            nonce: nonce.into(),
        }
    }
}
/// RFC 8489 §10 cryptographic credential material returned by [`super::AuthMiddleware::authenticate_stun`]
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

pub type StunAuthFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Option<StunSecret>, StunAuthError>> + Send + 'a>>;
