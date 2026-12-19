//! HTTP & RTSP client authentication helpers (RFC 7617 Basic, RFC 6750 Bearer, RFC 7616 Digest).

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use md5::{Digest as _, Md5};
use rand::Rng;
use sha2::Sha256;

use crate::errors::AuthChallengeError;

/// Client credentials applicable to HTTP (`HTTP-FLV`, `WHIP`/`WHEP`) and `RTSP` sessions.
#[derive(Clone, PartialEq, Eq)]
pub enum ClientAuth {
    /// RFC 6750 `Authorization: Bearer <token>` (sent preemptively).
    Bearer { token: String },
    /// Preemptive RFC 7617 `Authorization: Basic <base64>`.
    Basic { username: String, password: String },
    /// Reactive `401 Unauthorized` challenge-response supporting both `Digest` (RFC 7616) and `Basic`.
    UsernamePassword { username: String, password: String },
}

impl std::fmt::Debug for ClientAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Basic { .. } => "Basic(<redacted>)",
            Self::Bearer { .. } => "Bearer(<redacted>)",
            Self::UsernamePassword { .. } => "UsernamePassword(<redacted>)",
        })
    }
}

impl ClientAuth {
    /// Header value to attach preemptively on the initial request, if applicable.
    pub fn preemptive_header(&self) -> Option<String> {
        match self {
            Self::Bearer { token } => Some(format!("Bearer {token}")),
            Self::Basic { username, password } => Some(encode_basic_auth(username, password)),
            Self::UsernamePassword { .. } => None,
        }
    }

    pub fn credentials(&self) -> Option<(&str, &str)> {
        match self {
            Self::Bearer { .. } => None,
            Self::Basic { username, password } | Self::UsernamePassword { username, password } => {
                Some((username.as_str(), password.as_str()))
            }
        }
    }
}

pub fn encode_basic_auth(username: &str, password: &str) -> String {
    let raw = format!("{username}:{password}");
    format!("Basic {}", BASE64_STANDARD.encode(raw.as_bytes()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigestAlgorithm {
    Md5,
    Md5Sess,
    Sha256,
    Sha256Sess,
}

impl DigestAlgorithm {
    fn as_str(self) -> &'static str {
        match self {
            Self::Md5 => "MD5",
            Self::Md5Sess => "MD5-sess",
            Self::Sha256 => "SHA-256",
            Self::Sha256Sess => "SHA-256-sess",
        }
    }

    fn is_sess(self) -> bool {
        matches!(self, Self::Md5Sess | Self::Sha256Sess)
    }

    fn hash_hex(self, data: &[u8]) -> String {
        match self {
            Self::Md5 | Self::Md5Sess => {
                let mut h = Md5::new();
                h.update(data);
                hex_lower(&h.finalize())
            }
            Self::Sha256 | Self::Sha256Sess => {
                let mut h = Sha256::new();
                h.update(data);
                hex_lower(&h.finalize())
            }
        }
    }
}

/// Parsed `WWW-Authenticate` challenge from a `401 Unauthorized` HTTP or RTSP response.
#[derive(Clone, PartialEq, Eq)]
pub enum WwwAuthenticateChallenge {
    Basic {
        realm: Option<String>,
    },
    Digest {
        realm: String,
        nonce: String,
        opaque: Option<String>,
        algorithm: DigestAlgorithm,
        qop_auth: bool,
    },
}

impl std::fmt::Debug for WwwAuthenticateChallenge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Basic { .. } => f.debug_struct("Basic").finish_non_exhaustive(),
            Self::Digest {
                algorithm,
                qop_auth,
                ..
            } => f
                .debug_struct("Digest")
                .field("algorithm", algorithm)
                .field("qop_auth", qop_auth)
                .finish_non_exhaustive(),
        }
    }
}

impl WwwAuthenticateChallenge {
    /// Parse a single `WWW-Authenticate` header value.
    pub fn parse(header_value: &str) -> Result<Self, AuthChallengeError> {
        let trimmed = header_value.trim();
        let (scheme, rest) = match trimmed.split_once(char::is_whitespace) {
            Some((s, r)) => (s, r.trim()),
            None => (trimmed, ""),
        };

        if scheme.eq_ignore_ascii_case("Basic") {
            let params = parse_auth_params(rest);
            let realm = params
                .into_iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("realm"))
                .map(|(_, v)| v);
            return Ok(Self::Basic { realm });
        }

        if scheme.eq_ignore_ascii_case("Digest") {
            let params = parse_auth_params(rest);
            let mut realm = None;
            let mut nonce = None;
            let mut opaque = None;
            let mut algorithm = DigestAlgorithm::Md5;
            let mut qop_auth = false;

            for (k, v) in params {
                if k.eq_ignore_ascii_case("realm") {
                    realm = Some(v);
                } else if k.eq_ignore_ascii_case("nonce") {
                    nonce = Some(v);
                } else if k.eq_ignore_ascii_case("opaque") {
                    opaque = Some(v);
                } else if k.eq_ignore_ascii_case("algorithm") {
                    algorithm = if v.eq_ignore_ascii_case("MD5") {
                        DigestAlgorithm::Md5
                    } else if v.eq_ignore_ascii_case("MD5-sess") {
                        DigestAlgorithm::Md5Sess
                    } else if v.eq_ignore_ascii_case("SHA-256") {
                        DigestAlgorithm::Sha256
                    } else if v.eq_ignore_ascii_case("SHA-256-sess") {
                        DigestAlgorithm::Sha256Sess
                    } else {
                        return Err(AuthChallengeError::UnsupportedAlgorithm);
                    };
                } else if k.eq_ignore_ascii_case("qop") {
                    qop_auth = v
                        .split(',')
                        .any(|opt| opt.trim().eq_ignore_ascii_case("auth"));
                }
            }

            let realm = realm.ok_or(AuthChallengeError::MissingRealm)?;
            let nonce = nonce.ok_or(AuthChallengeError::MissingNonce)?;

            return Ok(Self::Digest {
                realm,
                nonce,
                opaque,
                algorithm,
                qop_auth,
            });
        }

        Err(AuthChallengeError::UnsupportedScheme)
    }

    /// Among the fields allowed by the caller, prefer Digest to Basic.
    /// Unknown schemes are ordinary negotiation. If no usable alternative
    /// exists, preserve the first failure in a recognized scheme.
    pub fn select<'a>(
        headers: impl IntoIterator<Item = &'a str>,
    ) -> Result<Option<Self>, AuthChallengeError> {
        let mut basic = None;
        let mut failure = None;
        for value in headers {
            match Self::parse(value) {
                Ok(challenge @ Self::Digest { .. }) => return Ok(Some(challenge)),
                Ok(challenge) => {
                    basic.get_or_insert(challenge);
                }
                Err(AuthChallengeError::UnsupportedScheme) => {}
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        match (basic, failure) {
            (None, Some(error)) => Err(error),
            (challenge, _) => Ok(challenge),
        }
    }

    /// Build an `Authorization` header value responding to this challenge.
    pub fn respond(
        &self,
        method: &str,
        digest_uri: &str,
        username: &str,
        password: &str,
        nc: u32,
        cnonce_override: Option<&str>,
    ) -> String {
        match self {
            Self::Basic { .. } => encode_basic_auth(username, password),
            Self::Digest {
                realm,
                nonce,
                opaque,
                algorithm,
                qop_auth,
            } => {
                let cnonce = match cnonce_override {
                    Some(c) => c.to_owned(),
                    None => {
                        let rand_u64: u64 = rand::rng().random();
                        format!("{rand_u64:016x}")
                    }
                };
                let nc_hex = format!("{nc:08x}");

                let base_ha1 =
                    algorithm.hash_hex(format!("{username}:{realm}:{password}").as_bytes());
                let ha1 = if algorithm.is_sess() {
                    algorithm.hash_hex(format!("{base_ha1}:{nonce}:{cnonce}").as_bytes())
                } else {
                    base_ha1
                };
                let ha2 = algorithm.hash_hex(format!("{method}:{digest_uri}").as_bytes());

                let response_hex = if *qop_auth {
                    algorithm
                        .hash_hex(format!("{ha1}:{nonce}:{nc_hex}:{cnonce}:auth:{ha2}").as_bytes())
                } else {
                    algorithm.hash_hex(format!("{ha1}:{nonce}:{ha2}").as_bytes())
                };

                let mut out = format!(
                    "Digest username=\"{}\", realm=\"{}\", nonce=\"{}\", uri=\"{}\", algorithm={}, response=\"{}\"",
                    escape_quoted(username),
                    escape_quoted(realm),
                    escape_quoted(nonce),
                    escape_quoted(digest_uri),
                    algorithm.as_str(),
                    response_hex
                );
                if *qop_auth {
                    out.push_str(&format!(
                        ", qop=auth, nc={nc_hex}, cnonce=\"{}\"",
                        escape_quoted(&cnonce)
                    ));
                }
                if let Some(op) = opaque {
                    out.push_str(&format!(", opaque=\"{}\"", escape_quoted(op)));
                }
                out
            }
        }
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn escape_quoted(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn parse_auth_params(input: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b',' || bytes[i].is_ascii_whitespace()) {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        let key = input[key_start..i].trim().to_owned();
        if i >= bytes.len() || bytes[i] != b'=' {
            i += 1;
            continue;
        }
        i += 1; // skip '='
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let val = if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let mut v = String::new();
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    v.push(bytes[i + 1] as char);
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    v.push(bytes[i] as char);
                    i += 1;
                }
            }
            v
        } else {
            let val_start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            input[val_start..i].trim().to_owned()
        };

        if !key.is_empty() {
            out.push((key, val));
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_redacted_in_debug_output() {
        for auth in [
            ClientAuth::Bearer {
                token: "unique-token".into(),
            },
            ClientAuth::Basic {
                username: "unique-login".into(),
                password: "unique-password".into(),
            },
            ClientAuth::UsernamePassword {
                username: "unique-login".into(),
                password: "unique-password".into(),
            },
        ] {
            assert!(!format!("{auth:?}").contains("unique-"));
        }
    }

    #[test]
    fn challenge_debug_omits_peer_parameters() {
        for header in [
            r#"Basic realm="PRIVATE_REALM""#,
            r#"Digest realm="PRIVATE_REALM", nonce="PRIVATE_NONCE", opaque="PRIVATE_OPAQUE", qop="auth""#,
        ] {
            let challenge = WwwAuthenticateChallenge::parse(header).unwrap();
            let debug = format!("{challenge:?} {challenge:#?}");
            assert!(debug.starts_with(header.split_once(' ').unwrap().0));
            assert!(!debug.contains("PRIVATE_"));
        }
    }

    #[test]
    fn selection_preserves_usable_alternatives_and_the_first_applicable_error() {
        let broken = r#"Digest realm="r""#;
        let valid = r#"Digest realm="r", nonce="n""#;
        assert!(matches!(
            WwwAuthenticateChallenge::select(["Other", broken, "Basic", valid]),
            Ok(Some(WwwAuthenticateChallenge::Digest { .. }))
        ));
        assert!(matches!(
            WwwAuthenticateChallenge::select([broken, "Basic"]),
            Ok(Some(WwwAuthenticateChallenge::Basic { .. }))
        ));
        assert_eq!(
            WwwAuthenticateChallenge::select(["Other", broken, "Digest"]),
            Err(AuthChallengeError::MissingNonce)
        );
        assert_eq!(WwwAuthenticateChallenge::select(["Other"]), Ok(None));
    }

    #[test]
    fn test_rfc2617_and_rfc7616_digest_vectors() {
        // Classic RFC 2617 §3.5 MD5 Digest vector
        let hdr = r#"Digest realm="testrealm@host.com", qop="auth,auth-int", nonce="dcd98b7102dd2f0e8b11d0f600bfb0c093", opaque="5ccc069c403ebaf9f0171e9517f40e41""#;
        let challenge = WwwAuthenticateChallenge::parse(hdr).unwrap();
        let auth = challenge.respond(
            "GET",
            "/dir/index.html",
            "Mufasa",
            "Circle Of Life",
            1,
            Some("0a4f113b"),
        );
        assert!(auth.contains(r#"response="6629fae49393a05397450978507c4ef1""#));
        assert!(auth.contains(r#"opaque="5ccc069c403ebaf9f0171e9517f40e41""#));

        // SHA-256 Digest challenge parsing & response
        let sha_hdr =
            r#"Digest realm="rtsp.yams.local", nonce="abc123xyz", algorithm=SHA-256, qop="auth""#;
        let sha_chal = WwwAuthenticateChallenge::parse(sha_hdr).unwrap();
        let sha_auth = sha_chal.respond(
            "DESCRIBE",
            "rtsp://127.0.0.1:8554/live/stream",
            "alice",
            "secret",
            1,
            Some("deadbeef"),
        );
        assert!(sha_auth.contains("algorithm=SHA-256"));
        assert!(sha_auth.contains("qop=auth, nc=00000001"));
    }
}
