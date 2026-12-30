//! HaiCrypt Keying Material (`KMREQ` / `KMRSP`) message and error wire syntax.
//!
//! Salt and wrapped key bytes are wrapped in redacted `InspectLabel` newtypes so
//! `WireInspect` records exact byte spans without printing secret material.

use std::{borrow::Cow, fmt};

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, SyntaxValue,
    WireDecode, WireEncode, WireInspect, WireSchema,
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

wire_codec::value_table! {
    KmPacketType, "srt.km_packet_type", media_standards::SRT_DRAFT_01, "3.2.2",
    [
        (Exact(0), Reserved, "Reserved", "Reserved packet type."),
        (Exact(1), Assigned, "MSmsg", "Media stream message."),
        (Exact(KM_PACKET_TYPE as u64), Assigned, "KMmsg", "Keying material message."),
        (Exact(7), Reserved, "ReservedForMpegTs", "Reserved to distinguish the MPEG-TS sync byte."),
    ]
}

wire_codec::value_table! {
    KmKeySpec, "srt.km_key_spec", media_standards::SRT_DRAFT_01, "3.2.2",
    [
        (Exact(KeySpec::Unencrypted as u64), Forbidden, "NoKeys", "No key is supplied, which is invalid in a key material message."),
        (Exact(KeySpec::Even as u64), Assigned, "Even", "The message supplies the even key."),
        (Exact(KeySpec::Odd as u64), Assigned, "Odd", "The message supplies the odd key."),
        (Exact(KeySpec::InvalidOrBoth as u64), Assigned, "Both", "The message supplies both even and odd keys."),
    ]
}

wire_codec::value_table! {
    KeyEncryptionKeyIndex, "srt.keki", media_standards::SRT_DRAFT_01, "3.2.2",
    [
        (Exact(0), Assigned, "Default", "Use the default key associated with this stream."),
        (Range(1, 255), Reserved, "ManualIndex", "Reserved for manually indexed keys."),
        (Range(256, u32::MAX as u64), Reserved, "Reserved", "Reserved for future key management use."),
    ]
}

wire_codec::value_table! {
    KmStreamEncapsulation, "srt.km_stream_encapsulation", media_standards::SRT_DRAFT_01, "3.2.2",
    [
        (Exact(0), Unspecified, "Unspecified", "Unspecified or determined by the KEKI context."),
        (Exact(1), Assigned, "MPEG-TS/UDP", "Transport stream carried over UDP."),
        (Exact(KM_SE_LIVE_TS as u64), Assigned, "MPEG-TS/SRT", "Transport stream carried over SRT."),
    ]
}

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

// The draft covers only the original modes. Keep references on those rows
// so the implementation's GCM extensions do not inherit a draft assignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "srt.km_cipher")]
#[repr(u8)]
pub enum KmCipher {
    /// No cipher selected here, or selection through the KEKI context.
    #[inspect(spec = media_standards::SRT_DRAFT_01, clause = "3.2.2")]
    None = 0,
    /// AES in counter mode.
    #[inspect(spec = media_standards::SRT_DRAFT_01, clause = "3.2.2")]
    AesCtr = 2,
    /// AES-GCM cipher extension.
    #[inspect(status = private)]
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
#[inspect(table = "srt.km_auth")]
#[repr(u8)]
pub enum KmAuth {
    /// No authenticator selected here, or selection through the KEKI context.
    #[inspect(spec = media_standards::SRT_DRAFT_01, clause = "3.2.2")]
    None = 0,
    /// Authentication provided by the AES-GCM extension.
    #[inspect(status = private)]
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
#[inspect(table = "srt.km_key_length_bytes", spec = media_standards::SRT_DRAFT_01, clause = "3.2.2")]
#[repr(usize)]
pub enum KmKeyLen {
    /// A 128-bit stream encryption key.
    #[default]
    Aes128 = 16,
    /// A 192-bit stream encryption key.
    Aes192 = 24,
    /// A 256-bit stream encryption key.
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

// The KM wire length is in words, the stored length in bytes and the
// handshake uses a third code space (Table 2).
wire_codec::value_table! {
    KmKeyLengthWords, "srt.km_key_length_words", media_standards::SRT_DRAFT_01, "3.2.2",
    [
        (Exact(KmKeyLen::Aes128.klen_div4() as u64), Assigned, "AES-128", "Four words per stream encryption key."),
        (Exact(KmKeyLen::Aes192.klen_div4() as u64), Assigned, "AES-192", "Six words per stream encryption key."),
        (Exact(KmKeyLen::Aes256.klen_div4() as u64), Assigned, "AES-256", "Eight words per stream encryption key."),
    ]
}

// libsrt 1.5.4 srt.h (SRT_KM_STATE) and crypto.cpp (processSrtMsg_KMRSP).
// SECURING and SECURED are local states, not one-word response codes.
macro_rules! km_error_codes {
    ($($(#[$attr:meta])* $variant:ident = $code:literal,)+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
        #[inspect(table = "srt.km_error_code", spec = media_standards::LIBSRT_1_5_4)]
        pub enum KmErrorCode {
            $(
                $(#[$attr])*
                #[inspect(value = $code, status = private)]
                $variant,
            )+
            #[inspect(none)]
            Unknown(u32),
        }

        impl KmErrorCode {
            pub const fn from_wire(raw: u32) -> Self {
                match raw {
                    $($code => Self::$variant,)+
                    other => Self::Unknown(other),
                }
            }

            pub const fn to_wire(self) -> u32 {
                match self {
                    $(Self::$variant => $code,)+
                    Self::Unknown(v) => v,
                }
            }
        }
    };
}

km_error_codes! {
    /// Unsecured stream. A responder may report this when it received no KMREQ.
    Unsecured = 0,
    /// No shared secret is configured.
    NoSecret = 3,
    /// The supplied secret does not match.
    BadSecret = 4,
    /// The cryptographic modes differ (libsrt 1.5.4 AEAD preview).
    BadCryptoMode = 5,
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
#[wire_transient(s_flag, domain = Reserved, doc = "S bit reserved for future use and set to zero.")]
#[wire_transient(version, domain = Fixed, doc = "3-bit key management protocol version (1).")]
#[wire_transient(
    packet_type, values = KmPacketType,
    doc = "4-bit key management packet type (2 for Keying Material)."
)]
#[wire_transient(resv1, domain = Reserved, doc = "Six reserved bits preceding the KK key-spec field.")]
#[wire_transient(se, values = KmStreamEncapsulation, doc = "Stream encapsulation type (2 for LiveTS).")]
#[wire_transient(resv2, domain = Reserved, doc = "Reserved 8-bit field following stream encapsulation.")]
#[wire_transient(resv3, domain = Reserved, doc = "Reserved 16-bit field preceding salt length.")]
#[wire_transient(slen_div4, domain = Numeric, doc = "Salt length in 32-bit words, zero when absent and four for a 128-bit salt.")]
#[wire_transient(klen_div4, values = KmKeyLengthWords, doc = "Stream encryption key length divided by 4 bytes.")]
pub struct KmMessage {
    /// Fixed HaiCrypt message signature (`0x2029`).
    #[wire(hex, domain = Fixed)]
    pub sign: u16,
    /// Two-bit indicator specifying even, odd, or both wrapped keys.
    #[wire(values = KmKeySpec)]
    pub key_spec: KeySpec,
    /// Key-encrypting key index (0 for default passphrase-derived KEK).
    #[wire(values = KeyEncryptionKeyIndex)]
    pub keki: u32,
    /// Symmetric cipher algorithm identifier.
    #[wire(values = KmCipher)]
    pub cipher: KmCipher,
    /// Authentication mode identifier.
    #[wire(values = KmAuth)]
    pub auth: KmAuth,
    /// Stream encryption key length (16, 24, or 32 bytes).
    #[wire(derived, values = KmKeyLen, unit = "bytes")]
    pub key_len: KmKeyLen,
    /// Random salt bytes used to derive the KEK (redacted in inspect labels).
    #[wire(domain = Bytes)]
    pub salt: RedactedSalt,
    /// Key-wrapped stream encryption keys (redacted in inspect labels).
    #[wire(domain = Opaque)]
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
        cursor.computed(Self::F.key_len, || {
            (SyntaxValue::UInt(key_len.as_bytes() as u64), None)
        });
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
#[wire(name = "srt_km_payload", version = 2, variant_scopes, spec = media_standards::SRT_DRAFT_01)]
#[wire_transient(error_code, values = KmErrorCode, hex, direct_only, spec = media_standards::LIBSRT_1_5_4,
    doc = "One-word KMRSP status (srt.h SRT_KM_STATE) in the native byte order of a little-endian libsrt peer.")]
pub enum KmPayload {
    /// Complete keying material message carrying wrapped stream encryption keys.
    Message(KmMessage),
    /// One-word key management status response.
    #[wire(direct_only, spec = media_standards::LIBSRT_1_5_4)]
    Error(KmErrorCode),
}

impl KmPayload {
    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SrtFormatResult<Self> {
        if cursor.remaining() == size_of::<u32>() {
            // processSrtMsg_KMREQ stores a native state word. Both sendSrtMsg
            // and fillHsExtKMRSP pre-swap it, cancelling CPacket's conversion.
            // Match little-endian libsrt peers without guessing from the code.
            let raw = cursor.scope(Self::F.error, |c| c.u32_le(Self::F.error_code))?;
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
                writer.write_u32_le(code.to_wire());
                Ok(())
            }
        }
    }
}
