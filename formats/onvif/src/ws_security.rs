//! ONVIF WS-Security `UsernameToken` `PasswordDigest` generation with redacted `Debug`.

use std::fmt;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use sha1::{Digest as _, Sha1};
use wire_codec::xml::write_escaped;

use crate::errors::{OnvifFormatError, OnvifFormatResult};

/// Secret-safe WS-Security `UsernameToken` credentials (`PasswordDigest`).
#[derive(Clone, PartialEq, Eq)]
pub struct UsernameToken {
    pub username: String,
    password_digest_b64: String,
    nonce_b64: String,
    created: String,
}

impl UsernameToken {
    /// Compute `PasswordDigest = Base64(SHA1(nonce_bytes || created_utf8 || password_utf8))`.
    pub fn new_digest(
        username: impl Into<String>,
        password: &str,
        nonce_bytes: &[u8],
        created_iso: impl Into<String>,
    ) -> Self {
        let created = created_iso.into();
        let mut hasher = Sha1::new();
        hasher.update(nonce_bytes);
        hasher.update(created.as_bytes());
        hasher.update(password.as_bytes());
        let digest = hasher.finalize();
        Self {
            username: username.into(),
            password_digest_b64: BASE64.encode(digest),
            nonce_b64: BASE64.encode(nonce_bytes),
            created,
        }
    }

    pub fn password_digest_b64(&self) -> &str {
        &self.password_digest_b64
    }

    pub fn nonce_b64(&self) -> &str {
        &self.nonce_b64
    }

    pub fn created(&self) -> &str {
        &self.created
    }

    /// Verify a candidate plaintext password against this digest token.
    pub fn verify_password(&self, password: &str) -> OnvifFormatResult<bool> {
        let nonce_bytes = BASE64
            .decode(&self.nonce_b64)
            .map_err(|_| OnvifFormatError::InvalidSecurity("invalid base64 nonce"))?;
        let mut hasher = Sha1::new();
        hasher.update(&nonce_bytes);
        hasher.update(self.created.as_bytes());
        hasher.update(password.as_bytes());
        let expected = BASE64.encode(hasher.finalize());
        Ok(constant_time_eq(
            expected.as_bytes(),
            self.password_digest_b64.as_bytes(),
        ))
    }

    pub fn to_soap_header_xml(&self) -> OnvifFormatResult<String> {
        let mut out = String::with_capacity(256);
        let esc = |o: &mut String, v: &str| -> OnvifFormatResult<()> {
            write_escaped(o, v).map_err(|_| OnvifFormatError::InvalidXml("invalid XML character"))
        };
        out.push_str(
            "<wsse:Security xmlns:wsse=\"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd\" \
             xmlns:wsu=\"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd\">",
        );
        out.push_str("<wsse:UsernameToken><wsse:Username>");
        esc(&mut out, &self.username)?;
        out.push_str("</wsse:Username><wsse:Password Type=\"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordDigest\">");
        esc(&mut out, &self.password_digest_b64)?;
        out.push_str("</wsse:Password><wsse:Nonce EncodingType=\"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-soap-message-security-1.0#Base64Binary\">");
        esc(&mut out, &self.nonce_b64)?;
        out.push_str("</wsse:Nonce><wsu:Created>");
        esc(&mut out, &self.created)?;
        out.push_str("</wsu:Created></wsse:UsernameToken></wsse:Security>");
        Ok(out)
    }
}

impl fmt::Debug for UsernameToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UsernameToken")
            .field("username", &self.username)
            .field("password_digest", &"[redacted]")
            .field("nonce", &"[redacted]")
            .field("created", &self.created)
            .finish()
    }
}

#[inline]
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
