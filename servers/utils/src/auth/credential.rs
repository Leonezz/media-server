use std::{collections::HashSet, fmt};

use base64::{Engine as _, engine::general_purpose::STANDARD};

#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub enum AuthCredential {
    #[default]
    None,
    Bearer(String),
    RawAuthorization(String),
    QueryToken(String),
    Moq {
        token_type: u64,
        value: Vec<u8>,
    },
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid authorization header")]
pub struct InvalidCredential;

impl AuthCredential {
    /// Build a typed HTTP Basic credential directly without round-tripping an Authorization header.
    pub fn basic(username: &str, password: &str) -> Result<Self, InvalidCredential> {
        if username.is_empty()
            || username.contains(':')
            || username.chars().any(char::is_control)
            || password.chars().any(char::is_control)
        {
            return Err(InvalidCredential);
        }
        let encoded = STANDARD.encode(format!("{username}:{password}"));
        Ok(Self::RawAuthorization(format!("Basic {encoded}")))
    }

    /// Build a typed Bearer credential directly after validating token syntax.
    pub fn bearer(token: &str) -> Result<Self, InvalidCredential> {
        let body = token.trim_end_matches('=');
        if body.is_empty()
            || token.contains(char::is_control)
            || !body
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-._~+/".contains(&c))
        {
            return Err(InvalidCredential);
        }
        Ok(Self::Bearer(token.to_owned()))
    }

    pub fn from_authorization_header(value: &str) -> Result<Self, InvalidCredential> {
        let (scheme, data) = value
            .trim_matches(' ')
            .split_once(' ')
            .ok_or(InvalidCredential)?;
        let data = data.trim_start_matches(' ');
        if data.is_empty()
            || value.contains(char::is_control)
            || data.contains(',') && !scheme.eq_ignore_ascii_case("digest")
        {
            return Err(InvalidCredential);
        }
        if scheme.eq_ignore_ascii_case("bearer") {
            let body = data.trim_end_matches('=');
            if body.is_empty()
                || !body
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-._~+/".contains(&c))
            {
                return Err(InvalidCredential);
            }
            Ok(Self::Bearer(data.to_owned()))
        } else if scheme.eq_ignore_ascii_case("basic") {
            let decoded = STANDARD.decode(data).map_err(|_| InvalidCredential)?;
            if !decoded.contains(&b':') || decoded.iter().any(u8::is_ascii_control) {
                return Err(InvalidCredential);
            }
            Ok(Self::RawAuthorization(value.to_owned()))
        } else if scheme.eq_ignore_ascii_case("digest") && valid_digest(data) {
            // The Digest verifier needs the original quoted fields for its challenge.
            Ok(Self::RawAuthorization(value.to_owned()))
        } else {
            Err(InvalidCredential)
        }
    }
}
impl fmt::Debug for AuthCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::None => "None",
            _ => "[redacted]",
        })
    }
}

/// Check the parameter envelope, including quoted commas and escaped quotes.
/// The policy verifies the nonce, challenge, URI and digest against its own state.
fn valid_digest(mut data: &str) -> bool {
    let mut seen = HashSet::new();
    loop {
        let Some((key, rest)) = data.split_once('=') else {
            return false;
        };
        let key = key.trim().to_ascii_lowercase();
        if key.is_empty() || !key.bytes().all(is_token) || !seen.insert(key) {
            return false;
        }
        let value = rest.trim_start();
        let rest = if let Some(quoted) = value.strip_prefix('"') {
            let mut escaped = false;
            let Some(end) = quoted.bytes().position(|byte| {
                if escaped {
                    escaped = false;
                    return false;
                }
                escaped = byte == b'\\';
                byte == b'"'
            }) else {
                return false;
            };
            &quoted[end + 1..]
        } else {
            let length = value.bytes().take_while(|&b| is_token(b)).count();
            if length == 0 {
                return false;
            }
            &value[length..]
        };
        match rest.trim_start() {
            "" => break,
            more => {
                let Some(next) = more.strip_prefix(',') else {
                    return false;
                };
                data = next;
            }
        }
    }
    (seen.contains("username") ^ seen.contains("username*"))
        && ["realm", "nonce", "uri", "response"]
            .iter()
            .all(|k| seen.contains(*k))
}

fn is_token(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_\x60|~".contains(&byte)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_invalid_credentials_are_not_anonymous() {
        assert!(AuthCredential::from_authorization_header("Basic dXNlcjpwYXNz").is_ok());
        let digest =
            r#"Digest username="a,b", nonce="n", realm="r", uri="/live/cam", response="abc""#;
        assert_eq!(
            AuthCredential::from_authorization_header(digest).unwrap(),
            AuthCredential::RawAuthorization(digest.into())
        );
        for input in [
            "",
            "Bearer",
            "Bearer ",
            "Bearer a b",
            "Bearer x,y",
            "Bearer a\r\nX: b",
            "other token",
            "Basic abc!",
            "Basic dXNlcg==",
            "Basic dToK",
            "Digest missing",
            "Digest username=x",
            "Digest username=x, nonce=y, realm=z, uri=x, response=1, nonce=y",
            "Digest username=x, nonce=y, realm=z, uri=x, response=1, Bearer bad",
            "Digest username=x, nonce=y, realm=z, uri=x, response=1, qop=\"open",
        ] {
            assert!(AuthCredential::from_authorization_header(input).is_err());
        }
    }
}
