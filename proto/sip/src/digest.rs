//! RFC 2617 / RFC 7616 SIP Digest authentication (`MD5`, `MD5-sess`, `SHA-256`, `qop="auth"`)
//! with constant-time comparison, nonce expiry, and optional GB 35114 verifier hook.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use md5::Md5;
use sha2::{Digest as _, Sha256};
use sip_formats::SipAuthHeader;

use crate::errors::{SipProtoError, SipProtoResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigestAlgorithm {
    Md5,
    Md5Sess,
    Sha256,
}

impl DigestAlgorithm {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Md5 => "MD5",
            Self::Md5Sess => "MD5-sess",
            Self::Sha256 => "SHA-256",
        }
    }

    pub fn parse(raw: Option<&str>) -> SipProtoResult<Self> {
        match raw.map(|s| s.to_ascii_uppercase()).as_deref() {
            None | Some("MD5") => Ok(Self::Md5),
            Some("MD5-SESS") => Ok(Self::Md5Sess),
            Some("SHA-256") => Ok(Self::Sha256),
            Some(_) => Err(SipProtoError::AuthFailed {
                reason: "unsupported digest algorithm",
            }),
        }
    }

    fn hash_hex(self, data: &str) -> String {
        match self {
            Self::Md5 | Self::Md5Sess => {
                let mut h = Md5::new();
                h.update(data.as_bytes());
                hex_lower(&h.finalize())
            }
            Self::Sha256 => {
                let mut h = Sha256::new();
                h.update(data.as_bytes());
                hex_lower(&h.finalize())
            }
        }
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

/// Constant-time ASCII/byte equality to avoid digest response timing leaks.
#[inline]
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[derive(Debug, Clone)]
pub struct DigestParams<'a> {
    pub algorithm: DigestAlgorithm,
    pub username: &'a str,
    pub realm: &'a str,
    pub password: &'a str,
    pub method: &'a str,
    pub uri: &'a str,
    pub nonce: &'a str,
    pub qop: Option<&'a str>,
    pub nc: Option<&'a str>,
    pub cnonce: Option<&'a str>,
}

pub fn compute_digest_response(p: DigestParams<'_>) -> SipProtoResult<String> {
    let ha1_base = p
        .algorithm
        .hash_hex(&format!("{}:{}:{}", p.username, p.realm, p.password));
    let ha1 = match p.algorithm {
        DigestAlgorithm::Md5Sess => {
            let cnonce = p.cnonce.ok_or(SipProtoError::AuthFailed {
                reason: "MD5-sess requires cnonce",
            })?;
            p.algorithm
                .hash_hex(&format!("{ha1_base}:{}:{cnonce}", p.nonce))
        }
        DigestAlgorithm::Md5 | DigestAlgorithm::Sha256 => ha1_base,
    };
    let ha2 = p.algorithm.hash_hex(&format!("{}:{}", p.method, p.uri));
    match p.qop {
        Some("auth") => {
            let nc = p.nc.ok_or(SipProtoError::AuthFailed {
                reason: "qop=auth requires nc",
            })?;
            let cnonce = p.cnonce.ok_or(SipProtoError::AuthFailed {
                reason: "qop=auth requires cnonce",
            })?;
            Ok(p.algorithm
                .hash_hex(&format!("{ha1}:{}:{nc}:{cnonce}:auth:{ha2}", p.nonce)))
        }
        None => Ok(p.algorithm.hash_hex(&format!("{ha1}:{}:{ha2}", p.nonce))),
        Some(_) => Err(SipProtoError::AuthFailed {
            reason: "unsupported qop value",
        }),
    }
}

/// Optional GB 35114 asymmetric challenge-response verifier hook (SM2/ECDSA).
pub trait Gb35114Verifier: Send + Sync {
    fn verify_auth(&self, device_id: &str, auth: &SipAuthHeader) -> bool;
}

/// Server-side Digest nonce tracker with expiration and bounded capacity.
#[derive(Clone)]
pub struct DigestChallengeManager {
    realm: String,
    algorithm: DigestAlgorithm,
    nonce_ttl: Duration,
    nonces: HashMap<String, Instant>,
    seq: u64,
    gb35114_verifier: Option<Arc<dyn Gb35114Verifier>>,
}

impl std::fmt::Debug for DigestChallengeManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DigestChallengeManager")
            .field("realm", &self.realm)
            .field("algorithm", &self.algorithm)
            .field("nonce_ttl", &self.nonce_ttl)
            .field("active_nonces", &self.nonces.len())
            .field("has_gb35114_verifier", &self.gb35114_verifier.is_some())
            .finish()
    }
}

impl DigestChallengeManager {
    const MAX_ACTIVE_NONCES: usize = 4096;

    pub fn new(realm: impl Into<String>, algorithm: DigestAlgorithm, nonce_ttl: Duration) -> Self {
        Self {
            realm: realm.into(),
            algorithm,
            nonce_ttl,
            nonces: HashMap::new(),
            seq: 0,
            gb35114_verifier: None,
        }
    }

    pub fn with_gb35114_verifier(mut self, verifier: Arc<dyn Gb35114Verifier>) -> Self {
        self.gb35114_verifier = Some(verifier);
        self
    }

    pub fn realm(&self) -> &str {
        &self.realm
    }

    pub fn issue_challenge(&mut self, now: Instant, stale: bool) -> String {
        self.evict_expired(now);
        if self.nonces.len() >= Self::MAX_ACTIVE_NONCES {
            self.nonces.clear();
        }
        self.seq = self.seq.wrapping_add(1);
        let nonce = self
            .algorithm
            .hash_hex(&format!("{}:{}:{:?}", self.realm, self.seq, now));
        self.nonces.insert(nonce.clone(), now + self.nonce_ttl);
        let stale_str = if stale { ", stale=true" } else { "" };
        format!(
            "Digest realm=\"{}\", nonce=\"{nonce}\", qop=\"auth\", algorithm={}{stale_str}",
            self.realm,
            self.algorithm.as_str()
        )
    }

    pub fn verify(
        &mut self,
        now: Instant,
        method: &str,
        expected_username: &str,
        password: &str,
        auth: &SipAuthHeader,
    ) -> SipProtoResult<()> {
        if auth.is_gb35114() {
            return match &self.gb35114_verifier {
                Some(v) if v.verify_auth(expected_username, auth) => Ok(()),
                _ => Err(SipProtoError::Gb35114Rejected),
            };
        }
        if !auth.scheme.eq_ignore_ascii_case("Digest") {
            return Err(SipProtoError::AuthFailed {
                reason: "unsupported auth scheme",
            });
        }
        let username = auth.username.as_deref().ok_or(SipProtoError::AuthFailed {
            reason: "missing username",
        })?;
        let realm = auth.realm.as_deref().ok_or(SipProtoError::AuthFailed {
            reason: "missing realm",
        })?;
        let nonce = auth.nonce.as_deref().ok_or(SipProtoError::AuthFailed {
            reason: "missing nonce",
        })?;
        let uri = auth.uri.as_deref().ok_or(SipProtoError::AuthFailed {
            reason: "missing uri",
        })?;
        let response = auth.response.as_deref().ok_or(SipProtoError::AuthFailed {
            reason: "missing response",
        })?;
        if username != expected_username || realm != self.realm {
            return Err(SipProtoError::AuthFailed {
                reason: "username or realm mismatch",
            });
        }
        self.evict_expired(now);
        let Some(&deadline) = self.nonces.get(nonce) else {
            return Err(SipProtoError::AuthFailed {
                reason: "unknown or expired nonce",
            });
        };
        if now >= deadline {
            self.nonces.remove(nonce);
            return Err(SipProtoError::AuthFailed {
                reason: "expired nonce",
            });
        }
        let algorithm = DigestAlgorithm::parse(auth.algorithm.as_deref())?;
        let expected = compute_digest_response(DigestParams {
            algorithm,
            username,
            realm,
            password,
            method,
            uri,
            nonce,
            qop: auth.qop.as_deref(),
            nc: auth.nc.as_deref(),
            cnonce: auth.cnonce.as_deref(),
        })?;
        if !constant_time_eq(
            expected.as_bytes(),
            response.to_ascii_lowercase().as_bytes(),
        ) {
            return Err(SipProtoError::AuthFailed {
                reason: "digest mismatch",
            });
        }
        Ok(())
    }

    fn evict_expired(&mut self, now: Instant) {
        self.nonces.retain(|_, &mut deadline| now < deadline);
    }
}

/// Build an RFC 7616/2617 `Authorization` header value in response to a `WWW-Authenticate` challenge.
pub fn build_digest_authorization(
    challenge: &SipAuthHeader,
    username: &str,
    password: &str,
    method: &str,
    uri: &str,
    nc: &str,
    cnonce: &str,
) -> SipProtoResult<String> {
    let realm = challenge
        .realm
        .as_deref()
        .ok_or(SipProtoError::AuthFailed {
            reason: "challenge missing realm",
        })?;
    let nonce = challenge
        .nonce
        .as_deref()
        .ok_or(SipProtoError::AuthFailed {
            reason: "challenge missing nonce",
        })?;
    let algorithm = DigestAlgorithm::parse(challenge.algorithm.as_deref())?;
    let qop = challenge
        .qop
        .as_deref()
        .and_then(|q| q.split(',').map(str::trim).find(|v| *v == "auth"));
    let response = compute_digest_response(DigestParams {
        algorithm,
        username,
        realm,
        password,
        method,
        uri,
        nonce,
        qop,
        nc: qop.map(|_| nc),
        cnonce: qop.map(|_| cnonce),
    })?;
    let mut header = format!(
        "Digest username=\"{username}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri}\", response=\"{response}\", algorithm={}",
        algorithm.as_str()
    );
    if qop.is_some() {
        header.push_str(&format!(", qop=auth, nc={nc}, cnonce=\"{cnonce}\""));
    }
    Ok(header)
}
