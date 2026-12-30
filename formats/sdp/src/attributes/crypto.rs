//! RFC 4568 SDES `a=crypto:` attribute with shared `TextInspect` grammar and secret redaction.

use std::{fmt, str::FromStr};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use wire_codec::{InspectLabel, StructSchema, TextCursor, TextInspect, WireSchema};

use crate::errors::SDPError;

// This identifies registered names only. Acceptance of a suite belongs to negotiation.
struct CryptoSuite;

impl wire_codec::InspectValues for CryptoSuite {
    const TABLE: &'static wire_codec::ValueTable = {
        use wire_codec::{RefRole, SpecRef, ValueInfo, ValueKey, ValueStatus, ValueTable};

        const SDES: &[SpecRef] =
            &[media_standards::RFC4568.reference(RefRole::ValueTable, Some("6.2"))];
        const GCM: &[SpecRef] =
            &[media_standards::RFC7714.reference(RefRole::ValueTable, Some("14.1"))];

        const fn suite(name: &'static str, refs: &'static [SpecRef]) -> ValueInfo {
            ValueInfo {
                key: ValueKey::Text(name),
                label: name,
                summary: None,
                status: ValueStatus::Assigned,
                refs,
            }
        }

        static TABLE: ValueTable = ValueTable::new(
            "sdp.crypto_suite",
            SDES,
            &[
                suite("AEAD_AES_128_GCM", GCM),
                suite("AEAD_AES_256_GCM", GCM),
                suite("AES_CM_128_HMAC_SHA1_32", SDES),
                suite("AES_CM_128_HMAC_SHA1_80", SDES),
                suite("F8_128_HMAC_SHA1_80", SDES),
            ],
        );
        &TABLE
    };
}

struct RedactedKey(Vec<u8>);

impl fmt::Display for RedactedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<redacted:{}B>", self.0.len())
    }
}

impl InspectLabel for RedactedKey {}

/// SDES crypto attribute carrying a tag, cryptographic suite, and inline master key material.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sdp_crypto", spec = media_standards::RFC4568, syntax = "9.1")]
#[wire_transient(
    ws1,
    domain = Fixed,
    doc = "Single ASCII space separating the crypto tag from the crypto suite."
)]
#[wire_transient(
    ws2,
    domain = Fixed,
    doc = "Single ASCII space separating the crypto suite from the key parameter."
)]
#[wire_transient(
    key_method,
    domain = Fixed,
    doc = "The inline key method specified for SRTP by RFC 4568."
)]
#[wire_transient(
    colon,
    domain = Fixed,
    doc = "Colon delimiter separating the key method token from the key info value."
)]
#[wire_transient(
    inline_key_b64,
    domain = Bytes,
    doc = "Base64-encoded inline SRTP master key and salt material."
)]
pub struct SdpCryptoAttribute {
    /// Positive decimal identifier matching offered and answered crypto attributes within a media stream.
    #[wire(domain = Identifier)]
    pub tag: u32,
    /// Cryptographic suite name identifying the SRTP encryption and authentication algorithms.
    #[wire(values = CryptoSuite)]
    pub suite: String,
    /// Decoded inline SRTP master key and master salt bytes.
    #[wire(skip)]
    pub key_salt: Vec<u8>,
}

// Never disclose SDES master key material in Debug output.
impl fmt::Debug for SdpCryptoAttribute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SdpCryptoAttribute")
            .field("tag", &self.tag)
            .field("suite", &self.suite)
            .field("key_salt_len", &self.key_salt.len())
            .finish_non_exhaustive()
    }
}

impl fmt::Display for SdpCryptoAttribute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} inline:{}",
            self.tag,
            self.suite,
            STANDARD.encode(&self.key_salt)
        )
    }
}

impl SdpCryptoAttribute {
    pub fn new(tag: u32, suite: impl Into<String>, key_salt: Vec<u8>) -> Self {
        Self {
            tag,
            suite: suite.into(),
            key_salt,
        }
    }

    pub fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, SDPError> {
        let f = &Self::F;
        let input = c.remaining_str();
        let (tag_str, rest1) = input
            .split_once(' ')
            .ok_or(SDPError::InvalidAttributeLine("crypto"))?;
        let tag = super::parse_uint::<u32>(c, f.tag, tag_str, "crypto.tag")?;
        if tag == 0 {
            return Err(SDPError::InvalidAttributeLine("crypto.tag"));
        }
        c.record_str(f.ws1, &input[tag_str.len()..tag_str.len() + 1]);

        let (suite_str, rest2) = rest1
            .split_once(' ')
            .ok_or(SDPError::InvalidAttributeLine("crypto.suite"))?;
        if suite_str.is_empty() {
            return Err(SDPError::InvalidAttributeLine("crypto.suite"));
        }
        c.record_str(f.suite, suite_str);
        c.record_str(f.ws2, &rest1[suite_str.len()..suite_str.len() + 1]);

        let Some((method, b64_and_tail)) = rest2.split_once(':') else {
            return Err(SDPError::InvalidAttributeLine("crypto.key_method"));
        };
        c.record_str(f.key_method, method);
        c.record_str(f.colon, &rest2[method.len()..method.len() + 1]);
        if !method.eq_ignore_ascii_case("inline") {
            return Err(SDPError::InvalidAttributeLine("crypto.key_method"));
        }
        // Fail closed on trailing whitespace, unsupported RFC 4568 session parameters,
        // or lifetime/MKI suffixes ('|') without leaving unread cursor bytes.
        if let Some(bad_idx) = b64_and_tail.find(|ch: char| ch.is_ascii_whitespace() || ch == '|') {
            let valid_prefix = &b64_and_tail[..bad_idx];
            if !valid_prefix.is_empty() {
                c.record_str(f.inline_key_b64, valid_prefix);
            }
            return Err(SDPError::InvalidAttributeLine("crypto.key_params"));
        }
        // Do not echo raw key material in errors or inspect labels.
        let key_salt = c
            .try_map_str(f.inline_key_b64, b64_and_tail, |b64| {
                if b64.is_empty() {
                    return Err(SDPError::InvalidAttributeLine("crypto.inline_key"));
                }
                STANDARD
                    .decode(b64)
                    .map(RedactedKey)
                    .map_err(|_| SDPError::InvalidAttributeLine("crypto.inline_key"))
            })?
            .0;
        Ok(Self {
            tag,
            suite: suite_str.to_owned(),
            key_salt,
        })
    }
}

impl TextInspect for SdpCryptoAttribute {
    type Error = SDPError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        Self::decode_text(c)
    }
}

impl FromStr for SdpCryptoAttribute {
    type Err = SDPError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crypto_text_inspect_tracks_spans_and_redacts_key_material() {
        let key = vec![0x42u8; 28];
        let b64 = STANDARD.encode(&key);
        let line = format!("1 AEAD_AES_128_GCM inline:{b64}");
        let report = SdpCryptoAttribute::inspect_text(&line);
        let parsed = report.parsed.unwrap();
        assert_eq!(parsed.tag, 1);
        assert_eq!(parsed.suite, "AEAD_AES_128_GCM");
        let suite = report.tree.find_by_path("suite").unwrap();
        assert_eq!(suite.value_info().unwrap().label, "AEAD_AES_128_GCM");
        assert_eq!(
            suite.semantics().refs().next().unwrap().citation(),
            "RFC 7714 §14.1"
        );
        assert_eq!(parsed.key_salt, key);
        assert!(!format!("{parsed:?}").contains(&b64));
        assert_eq!(parsed.to_string(), line);

        assert_eq!(
            report.tree.find_by_path("tag").unwrap().span.byte_range(),
            0..1
        );
        assert_eq!(
            report.tree.find_by_path("suite").unwrap().span.byte_range(),
            2..18
        );
        assert_eq!(
            report
                .tree
                .find_by_path("inline_key_b64")
                .unwrap()
                .span
                .byte_range(),
            26..(26 + b64.len())
        );

        let bad_b64 = "1 AEAD_AES_128_GCM inline:!!!PRIVATE_KEY!!!";
        let bad = SdpCryptoAttribute::inspect_text(bad_b64);
        let err = bad.parsed.unwrap_err();
        assert!(!err.to_string().contains("PRIVATE_KEY"));
        let node = bad.tree.find_by_path("inline_key_b64").unwrap();
        assert_eq!(node.status, wire_codec::NodeStatus::Invalid);

        // Trailing whitespace and unsupported RFC 4568 session parameters fail closed.
        for rejected in [
            format!("1 AEAD_AES_128_GCM inline:{b64} "),
            format!("1 AEAD_AES_128_GCM inline:{b64} UNENCRYPTED_SRTP"),
            format!("1 AEAD_AES_128_GCM inline:{b64} UNAUTHENTICATED_SRTP"),
            format!("1 AEAD_AES_128_GCM inline:{b64}|2^20"),
            "1 AEAD_AES_128_GCM inline:".to_owned(),
        ] {
            assert!(
                SdpCryptoAttribute::parse_text(&rejected).is_err(),
                "expected rejection for: {rejected:?}"
            );
        }
    }
}
