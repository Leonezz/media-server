//! Registered and private payload boundaries in §§5.17.4, 5.17.13,
//! 6.16.4 and 6.16.12. All ranges are relative to the OBU payload.

use std::{fmt, ops::Range};

use codec_video_metadata::RegisteredData;
use wire_codec::{ByteCursor, WireSchema};

use crate::errors::Av2CodecResult;

/// The country and recognized provider syntax come from the common T.35
/// parser. The opaque suffix, if present, is owned by the application.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "metadata_itut_t35", spec = media_standards::AV2, syntax = "5.17.4", semantics = "6.16.4")]
pub struct Av2ItutT35 {
    /// Country code, optional extension, and known provider fields.
    #[wire(domain = Structure)]
    pub registered: Box<RegisteredData>,
    /// Whole provider region, including any interpreted provider fields.
    #[wire(skip)]
    pub itu_t_t35_payload_bytes: Range<u32>,
    /// Bytes beyond the recognized registration, if any.
    #[wire(rename = "itu_t_t35_payload_bytes", domain = Opaque)]
    pub unparsed: Option<Range<u32>>,
}

impl fmt::Debug for Av2ItutT35 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Av2ItutT35")
            .field("country_code", &self.registered.itu_t_t35_country_code)
            .field("provider_bytes", &self.itu_t_t35_payload_bytes.len())
            .finish_non_exhaustive()
    }
}

impl Av2ItutT35 {
    pub(super) fn parse(c: &mut impl ByteCursor, range: Range<u32>) -> Av2CodecResult<Self> {
        // All layouts recognized by the common parser, including three
        // HDR windows and both 25x25 grids, fit in this prefix.
        const REGISTERED_PREFIX: usize = 1024;
        let f = Self::F;
        let registered = c.msb_prefix::<REGISTERED_PREFIX, _, _, _, _>(f.registered, |b| {
            codec_video_metadata::registered(b)
        })?;
        let country_bytes =
            1 + u32::from(registered.itu_t_t35_country_code_extension_byte.is_some());
        let itu_t_t35_payload_bytes = range.start + country_bytes..range.end;
        if itu_t_t35_payload_bytes.is_empty() {
            // §6.16.4 requires at least one provider byte even when the
            // issuing administration defines a layout we do not recognize.
            c.bytes(f.unparsed, 1)?;
        }
        let unparsed = c.has_remaining().then(|| {
            let start = range.end - c.remaining() as u32;
            c.remaining_bytes(f.unparsed);
            start..range.end
        });
        Ok(Self {
            registered: Box::new(registered),
            itu_t_t35_payload_bytes,
            unparsed,
        })
    }

    pub(super) fn retained_heap_bytes(&self) -> usize {
        size_of::<RegisteredData>() + self.registered.retained_heap_bytes()
    }
}

/// Unregistered data is identified by its 128-bit UUID. AV2 does not
/// assign a syntax to the following bytes. An empty byte range is legal.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "metadata_user_data_unregistered", spec = media_standards::AV2, syntax = "5.17.13", semantics = "6.16.12")]
pub struct Av2UserDataUnregistered {
    /// UUID in original network byte order.
    #[wire(hex, domain = Identifier)]
    pub uuid_iso_iec_11578: [u8; 16],
    /// Private extensible data after the UUID.
    #[wire(domain = Opaque)]
    pub user_data_payload_byte: Range<u32>,
}

impl fmt::Debug for Av2UserDataUnregistered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Av2UserDataUnregistered")
            .field("data_len", &self.user_data_payload_byte.len())
            .finish_non_exhaustive()
    }
}

impl Av2UserDataUnregistered {
    pub(super) fn parse(c: &mut impl ByteCursor, range: Range<u32>) -> Av2CodecResult<Self> {
        let f = Self::F;
        let uuid_iso_iec_11578 = c.array(f.uuid_iso_iec_11578)?;
        let user_data_payload_byte = range.end - c.remaining() as u32..range.end;
        if c.has_remaining() {
            c.remaining_bytes(f.user_data_payload_byte);
        }
        Ok(Self {
            uuid_iso_iec_11578,
            user_data_payload_byte,
        })
    }
}
