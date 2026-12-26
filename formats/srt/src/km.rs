//! HaiCrypt Keying Material (`KMREQ` / `KMRSP`) message and error wire syntax.
//!
//! Salt and wrapped key bytes are wrapped in redacted `InspectLabel` newtypes so
//! `WireInspect` records exact byte spans without printing secret material.

use std::{borrow::Cow, fmt};

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireDecode,
    WireEncode, WireInspect, WireSchema,
};

use crate::{
    errors::{SrtFormatError, SrtFormatResult},
    header::KeySpec,
};

pub const KM_SIGNATURE: u16 = 0x2029;
pub const KM_VERSION: u8 = 1;
pub const KM_PACKET_TYPE: u8 = 2;
pub const KM_SE_LIVE_TS: u8 = 2;
pub const KM_SALT_LEN: usize = 16;

/// Redacted wrapper for cryptographic salt bytes inside `WireInspect` trees.
#[derive(Clone, PartialEq, Eq)]
pub struct RedactedSalt(pub [u8; KM_SALT_LEN]);

impl fmt::Debug for RedactedSalt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted salt>")
    }
}

impl InspectLabel for RedactedSalt {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(Cow::Borrowed("<redacted salt>"))
    }
}

/// Redacted wrapper for RFC 3394 wrapped key bytes inside `WireInspect` trees.
#[derive(Clone, PartialEq, Eq)]
pub struct RedactedWrappedKeys(pub Bytes);

impl fmt::Debug for RedactedWrappedKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<redacted {}B>", self.0.len())
    }
}

impl InspectLabel for RedactedWrappedKeys {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(Cow::Owned(format!("<redacted {}B>", self.0.len())))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[repr(u8)]
pub enum KmCipher {
    None = 0,
    AesCtr = 2,
    AesGcm = 4,
}

impl KmCipher {
    pub const fn from_wire(raw: u8) -> SrtFormatResult<Self> {
        match raw {
            0 => Ok(Self::None),
            2 => Ok(Self::AesCtr),
            4 => Ok(Self::AesGcm),
            _ => Err(SrtFormatError::InvalidKm("unsupported cipher")),
        }
    }

    pub const fn to_wire(self) -> u8 {
        self as u8
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[repr(u8)]
pub enum KmAuth {
    None = 0,
    AesGcm = 1,
}

impl KmAuth {
    pub const fn from_wire(raw: u8) -> SrtFormatResult<Self> {
        match raw {
            0 => Ok(Self::None),
            1 => Ok(Self::AesGcm),
            _ => Err(SrtFormatError::InvalidKm("unsupported auth")),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[repr(usize)]
pub enum KmKeyLen {
    #[default]
    Aes128 = 16,
    Aes192 = 24,
    Aes256 = 32,
}

impl KmKeyLen {
    pub const fn from_bytes(len: usize) -> SrtFormatResult<Self> {
        match len {
            16 => Ok(Self::Aes128),
            24 => Ok(Self::Aes192),
            32 => Ok(Self::Aes256),
            _ => Err(SrtFormatError::InvalidKm("invalid key length")),
        }
    }

    pub const fn as_bytes(self) -> usize {
        self as usize
    }

    pub const fn encryption_field(self) -> u16 {
        match self {
            Self::Aes128 => 2,
            Self::Aes192 => 3,
            Self::Aes256 => 4,
        }
    }

    pub const fn from_encryption_field(raw: u16) -> Option<Self> {
        match raw {
            2 => Some(Self::Aes128),
            3 => Some(Self::Aes192),
            4 => Some(Self::Aes256),
            _ => None,
        }
    }

    pub const fn klen_div4(self) -> u8 {
        (self.as_bytes() / 4) as u8
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
pub enum KmErrorCode {
    NoSecret,
    BadSecret,
    BadCryptoMode,
    Unknown(u32),
}

impl KmErrorCode {
    pub const fn from_wire(raw: u32) -> Self {
        match raw {
            0 => Self::NoSecret,
            3 => Self::BadSecret,
            4 => Self::BadCryptoMode,
            other => Self::Unknown(other),
        }
    }

    pub const fn to_wire(self) -> u32 {
        match self {
            Self::NoSecret => 0,
            Self::BadSecret => 3,
            Self::BadCryptoMode => 4,
            Self::Unknown(v) => v,
        }
    }
}

/// HaiCrypt Keying Material (`KMREQ` / `KMRSP`) message body.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "srt_km_message", spec = media_standards::SRT_DRAFT_01)]
#[wire_scope(
    header_bits,
    doc = "First byte containing the S flag, KM version, and packet type."
)]
#[wire_scope(
    key_spec_bits,
    doc = "Reserved bits and 2-bit key-slot indicator (`KK`)."
)]
#[wire_transient(s_flag, doc = "Signature flag bit (0 for standard KM messages).")]
#[wire_transient(version, doc = "3-bit key management protocol version (1).")]
#[wire_transient(
    packet_type,
    doc = "4-bit key management packet type (2 for Keying Material)."
)]
#[wire_transient(resv1, doc = "Six reserved bits preceding the KK key-spec field.")]
#[wire_transient(se, doc = "Stream encapsulation type (2 for LiveTS).")]
#[wire_transient(resv2, doc = "Reserved 8-bit field following stream encapsulation.")]
#[wire_transient(resv3, doc = "Reserved 16-bit field preceding salt length.")]
#[wire_transient(slen_div4, doc = "Salt length divided by 4 bytes.")]
#[wire_transient(klen_div4, doc = "Stream encryption key length divided by 4 bytes.")]
pub struct KmMessage {
    /// Fixed HaiCrypt message signature (`0x2029`).
    #[wire(hex)]
    pub sign: u16,
    /// Two-bit indicator specifying even, odd, or both wrapped keys.
    pub key_spec: KeySpec,
    /// Key-encrypting key index (0 for default passphrase-derived KEK).
    pub keki: u32,
    /// Symmetric cipher algorithm identifier.
    pub cipher: KmCipher,
    /// Authentication mode identifier.
    pub auth: KmAuth,
    /// Stream encryption key length (16, 24, or 32 bytes).
    pub key_len: KmKeyLen,
    /// Random salt bytes used to derive the KEK (redacted in inspect labels).
    pub salt: RedactedSalt,
    /// Key-wrapped stream encryption keys (redacted in inspect labels).
    pub wrapped_keys: RedactedWrappedKeys,
}

impl KmMessage {
    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SrtFormatResult<Self> {
        cursor.msb_fields::<1, _, _, _, _>(Self::F.header_bits, |bc| {
            bc.try_map_bits(Self::F.s_flag, 1, |raw| {
                if raw != 0 {
                    Err(SrtFormatError::InvalidKm("KM S flag must be 0"))
                } else {
                    Ok(false)
                }
            })?;
            bc.try_map_bits(Self::F.version, 3, |raw| {
                if raw != u64::from(KM_VERSION) {
                    Err(SrtFormatError::InvalidKm("invalid KM version"))
                } else {
                    Ok(KM_VERSION)
                }
            })?;
            bc.try_map_bits(Self::F.packet_type, 4, |raw| {
                if raw != u64::from(KM_PACKET_TYPE) {
                    Err(SrtFormatError::InvalidKm("invalid KM packet type"))
                } else {
                    Ok(KM_PACKET_TYPE)
                }
            })?;
            Ok::<_, SrtFormatError>(())
        })?;
        let sign = cursor.try_map_u16_be(Self::F.sign, |v| {
            if v != KM_SIGNATURE {
                Err(SrtFormatError::InvalidKm("invalid KM signature"))
            } else {
                Ok(v)
            }
        })?;
        let key_spec = cursor.msb_fields::<1, _, _, _, _>(Self::F.key_spec_bits, |bc| {
            let _ = bc.u8_bits(Self::F.resv1, 6)?;
            bc.try_map_bits(Self::F.key_spec, 2, |raw| {
                let kk = KeySpec::from_bits(raw as u8);
                if kk == KeySpec::Unencrypted {
                    Err(SrtFormatError::InvalidKm("KM KK cannot be 0b00"))
                } else {
                    Ok(kk)
                }
            })
        })?;
        let keki = cursor.u32_be(Self::F.keki)?;
        let cipher = cursor.try_map_u8(Self::F.cipher, KmCipher::from_wire)?;
        let auth = cursor.try_map_u8(Self::F.auth, KmAuth::from_wire)?;
        let _se = cursor.try_map_u8(Self::F.se, |v| {
            if v != KM_SE_LIVE_TS {
                Err(SrtFormatError::InvalidKm("unsupported KM SE"))
            } else {
                Ok(v)
            }
        })?;
        let _ = cursor.u8(Self::F.resv2)?;
        let _ = cursor.u16_be(Self::F.resv3)?;
        let _slen_div4 = cursor.try_map_u8(Self::F.slen_div4, |v| {
            if usize::from(v) * 4 != KM_SALT_LEN {
                Err(SrtFormatError::InvalidKm("unsupported KM salt length"))
            } else {
                Ok(v)
            }
        })?;
        let key_len = cursor.try_map_u8(Self::F.klen_div4, |v| {
            KmKeyLen::from_bytes(usize::from(v) * 4)
        })?;
        let salt_bytes = cursor.try_map_bytes(Self::F.salt, KM_SALT_LEN, |b| {
            let mut arr = [0u8; KM_SALT_LEN];
            arr.copy_from_slice(&b);
            Ok::<_, SrtFormatError>(RedactedSalt(arr))
        })?;
        let key_count = match key_spec {
            KeySpec::Even | KeySpec::Odd => 1usize,
            KeySpec::InvalidOrBoth => 2usize,
            KeySpec::Unencrypted => unreachable!("checked above"),
        };
        let expected_wrapped = key_count * key_len.as_bytes() + 8;
        let wrapped = cursor.try_map_bytes(Self::F.wrapped_keys, expected_wrapped, |b| {
            Ok::<_, SrtFormatError>(RedactedWrappedKeys(b))
        })?;
        Ok(Self {
            sign,
            key_spec,
            keki,
            cipher,
            auth,
            key_len,
            salt: salt_bytes,
            wrapped_keys: wrapped,
        })
    }

    pub fn encoded_len(&self) -> usize {
        16 + KM_SALT_LEN + self.wrapped_keys.0.len()
    }
}

impl WireInspect for KmMessage {
    type Error = SrtFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SrtFormatResult<Self> {
        Self::decode_wire(cursor)
    }
}

impl WireDecode for KmMessage {
    type Error = SrtFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> SrtFormatResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for KmMessage {
    type Error = SrtFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> SrtFormatResult<()> {
        let key_count = match self.key_spec {
            KeySpec::Even | KeySpec::Odd => 1usize,
            KeySpec::InvalidOrBoth => 2usize,
            KeySpec::Unencrypted => return Err(SrtFormatError::InvalidKm("KM KK cannot be 0b00")),
        };
        if self.wrapped_keys.0.len() != key_count * self.key_len.as_bytes() + 8 {
            return Err(SrtFormatError::InvalidKm("wrapped key length mismatch"));
        }
        writer.transaction(|w| {
            w.write_u8((KM_VERSION << 4) | KM_PACKET_TYPE);
            w.write_u16_be(self.sign);
            w.write_u8(self.key_spec as u8);
            w.write_u32_be(self.keki);
            w.write_u8(self.cipher.to_wire());
            w.write_u8(self.auth as u8);
            w.write_u8(KM_SE_LIVE_TS);
            w.write_u8(0);
            w.write_u16_be(0);
            w.write_u8((KM_SALT_LEN / 4) as u8);
            w.write_u8(self.key_len.klen_div4());
            w.write_slice(&self.salt.0);
            w.write_slice(&self.wrapped_keys.0);
            Ok(())
        })
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

/// Keying material extension or control packet payload (message or 32-bit error code).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "srt_km_payload", variant_scopes, spec = media_standards::SRT_DRAFT_01)]
#[wire_transient(error_code, hex, doc = "32-bit key management error code.")]
pub enum KmPayload {
    /// Complete keying material message carrying wrapped stream encryption keys.
    Message(KmMessage),
    /// Four-byte key management error response code.
    Error(KmErrorCode),
}

impl KmPayload {
    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SrtFormatResult<Self> {
        if cursor.remaining() == 4 {
            let raw = cursor.scope(Self::F.error, |c| c.u32_be(Self::F.error_code))?;
            Ok(Self::Error(KmErrorCode::from_wire(raw)))
        } else {
            Ok(Self::Message(
                cursor.scope(Self::F.message, KmMessage::decode_wire)?,
            ))
        }
    }
}

impl WireInspect for KmPayload {
    type Error = SrtFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SrtFormatResult<Self> {
        Self::decode_wire(cursor)
    }
}

impl WireDecode for KmPayload {
    type Error = SrtFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> SrtFormatResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for KmPayload {
    type Error = SrtFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> SrtFormatResult<()> {
        match self {
            Self::Message(m) => m.encode(writer),
            Self::Error(code) => {
                writer.write_u32_be(code.to_wire());
                Ok(())
            }
        }
    }
}
