use bytes::{Buf, Bytes, BytesMut};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, WireCodecError, WireDecode,
    WireEncode, WireInspect, WireInspectWith, WireSchema,
};

use super::streaming::read_nul_utf8;
use crate::{
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::{FullBoxHeader, RawBox, decode_child_boxes, encode_box, finish_exact_sub},
};

/// `ProtectionSystemSpecificHeaderBox` (`pssh` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "pssh", spec = media_standards::ISO_23001_7_2023, syntax = "8.1")]
#[wire_transient(
    kid_count,
    domain = Numeric,
    doc = "Number of 16-byte key identifiers in key_ids, present only in version 1."
)]
#[wire_transient(
    data_size,
    domain = Numeric,
    doc = "Byte length of the system-specific data payload that follows."
)]
pub struct ProtectionSystemSpecificHeaderBox {
    /// FullBox version and flags. Version 0 omits key_ids, while version 1 includes kid_count and key_ids.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// 16-byte UUID identifying the content protection system that interprets data.
    #[wire(domain = Identifier, hex)]
    pub system_id: [u8; 16],
    /// List of 16-byte content key identifiers (KIDs) referenced by this header, present only in version 1.
    #[wire(domain = Identifier)]
    pub key_ids: Vec<[u8; 16]>,
    /// Protection-system-specific payload bytes of length data_size.
    #[wire(domain = Opaque)]
    pub data: Bytes,
}

impl WireInspect for ProtectionSystemSpecificHeaderBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version > 1 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::PSSH,
                version: full_header.version,
            });
        }
        let system_id = c.array::<16>(f.system_id)?;
        let mut key_ids = Vec::new();
        if full_header.version >= 1 {
            let count = c.u32_be(f.kid_count)? as usize;
            let expected = count
                .checked_mul(16)
                .and_then(|n| n.checked_add(4))
                .ok_or(Mp4FormatError::SizeOverflow("pssh key_ids"))?;
            if c.remaining() < expected {
                return Err(Mp4FormatError::BoxTruncated {
                    box_type: FourCC::PSSH,
                    expected: expected as u64,
                    actual: c.remaining() as u64,
                });
            }
            key_ids.reserve(count);
            for idx in 0..count {
                let raw = c.bytes_indexed(f.key_ids, idx as u32, 16)?;
                let mut kid = [0u8; 16];
                kid.copy_from_slice(&raw);
                key_ids.push(kid);
            }
        }
        let data_size = c.u32_be(f.data_size)? as usize;
        if c.remaining() < data_size {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::PSSH,
                expected: data_size as u64,
                actual: c.remaining() as u64,
            });
        }
        let data = c.bytes(f.data, data_size)?;
        Ok(Self {
            full_header,
            system_id,
            key_ids,
            data,
        })
    }
}

impl WireDecode for ProtectionSystemSpecificHeaderBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for ProtectionSystemSpecificHeaderBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if self.full_header.version > 1 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::PSSH,
                version: self.full_header.version,
            });
        }
        let data_size = u32::try_from(self.data.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("pssh data size"))?;
        let version = u8::from(self.full_header.version >= 1 || !self.key_ids.is_empty());
        FullBoxHeader::new(version, self.full_header.flags).encode(writer)?;
        writer.write_slice(&self.system_id);
        if version >= 1 {
            let kid_count = u32::try_from(self.key_ids.len())
                .map_err(|_| Mp4FormatError::SizeOverflow("pssh kid count"))?;
            writer.write_u32_be(kid_count);
            for kid in &self.key_ids {
                writer.write_slice(kid);
            }
        }
        writer.write_u32_be(data_size);
        writer.write_slice(&self.data);
        Ok(())
    }
}

/// `OriginalFormatBox` (`frma`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "frma", spec = media_standards::ISO_14496_12_2026, syntax = "13.4.3.2")]
pub struct OriginalFormatBox {
    /// FourCC of the original unprotected sample entry format replaced by the protected sample entry.
    #[wire(values = crate::box_type::SampleEntryFormat, fourcc)]
    pub data_format: FourCC,
}

impl WireInspect for OriginalFormatBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        Ok(Self {
            data_format: FourCC::from_be_u32(c.u32_be(f.data_format)?),
        })
    }
}

impl WireDecode for OriginalFormatBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for OriginalFormatBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_slice(self.data_format.as_bytes());
        Ok(())
    }
}

// Protection/restriction schemes and per-sample auxiliary formats are
// separate MP4RA registries. Only their common encryption entries overlap.
const SVE1: FourCC = FourCC(*b"sve1");
struct SchemeType;
struct AuxiliaryInfoType;

crate::fourcc::fourcc_table! {
    SchemeType, "mp4.schm.scheme_type",
    [
        (media_standards::ISO_14496_12_2026, Some("13.4.6.3")),
        (media_standards::MP4RA_SCHEMES_20261120, None),
    ],
    [
        FourCC::CENC.value("Common encryption with AES in counter mode."),
        FourCC::CENS.value("Pattern encryption with AES in counter mode."),
        FourCC::CBC1.value("Common encryption with AES in CBC mode."),
        FourCC::CBCS.value("Pattern encryption with AES in CBC mode."),
        SVE1.value("Content-sensitive encryption in counter mode."),
        FourCC::registered(b"cpcm", "DVB content protection and copy management."),
        FourCC::registered(b"cva1", "CBC-mode sample variants."),
        FourCC::registered(b"cva2", "Counter-mode sample variants, superseding cvar."),
        FourCC::registered(b"cvar", "Original counter-mode sample variant scheme."),
        FourCC::registered(b"odkm", "OMA DRM key management."),
        FourCC::registered(b"aSEI", "Video restricted by supplemental enhancement information."),
        FourCC::registered(b"ecov", "Region-wise packed omnidirectional video allowing overlays."),
        FourCC::registered(b"erc2", "Equirectangular or cubemap video with derived region packing."),
        FourCC::registered(b"ercm", "Equirectangular or cubemap video with signalled region packing."),
        FourCC::registered(b"erpv", "Equirectangular video without region packing."),
        FourCC::registered(b"fodv", "Extensible fisheye omnidirectional video."),
        FourCC::registered(b"meov", "Closed mesh omnidirectional video scheme."),
        FourCC::registered(b"modv", "Extensible mesh omnidirectional video scheme."),
        FourCC::registered(b"podv", "Projection-based omnidirectional video."),
        FourCC::registered(b"stvi", "Restricted stereoscopic video."),
        FourCC::registered(b"vvvc", "Restricted video component of V3C content."),
        FourCC::registered(b"csch", "A compatible restriction scheme."),
        FourCC::registered(b"spkt", "A track carrying packed samples."),
        FourCC::registered(b"essg", "Samples using essential sample groups."),
    ]
}

crate::fourcc::fourcc_table! {
    AuxiliaryInfoType, "mp4.aux_info_type",
    [(media_standards::MP4RA_AUX_INFO_TYPES_20261120, None)],
    [
        FourCC::CENC.value("Auxiliary data for counter-mode sample encryption."),
        FourCC::CENS.value("Auxiliary data for counter-mode pattern encryption."),
        FourCC::CBC1.value("Auxiliary data for CBC sample encryption."),
        FourCC::CBCS.value("Auxiliary data for CBC pattern encryption."),
        SVE1.value("Auxiliary data for content-sensitive encryption."),
        FourCC::registered(b"stai", "Per-sample International Atomic Time timestamp."),
        FourCC::registered(b"suid", "Per-sample content UUID."),
    ]
}

/// `SchemeTypeBox` (`schm` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "schm", spec = media_standards::ISO_14496_12_2026, syntax = "13.4.6.2")]
pub struct SchemeTypeBox {
    /// FullBox version (must be 0) and flags. Bit 0 (0x000001) indicates that scheme_uri is present.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// FourCC selecting the protection or restriction scheme (for example, cenc or cbcs).
    #[wire(values = SchemeType, fourcc)]
    pub scheme_type: FourCC,
    /// 32-bit scheme version number defined by scheme_type.
    #[wire(domain = Contextual)]
    pub scheme_version: u32,
    /// Optional NUL-terminated UTF-8 URI for obtaining scheme support, present when flags bit 0 (0x000001) is set.
    #[wire(domain = Text)]
    pub scheme_uri: Option<String>,
}

impl WireInspect for SchemeTypeBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::SCHM))?;
        let scheme_type = FourCC::from_be_u32(c.u32_be(f.scheme_type)?);
        let scheme_version = c.u32_be(f.scheme_version)?;
        let scheme_uri = if (full_header.flags & 0x0000_0001) != 0 {
            let uri = read_nul_utf8(c, f.scheme_uri, FourCC::SCHM, "scheme_uri")?;
            if c.has_remaining() {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::SCHM,
                    field: "scheme_uri",
                    reason: "unexpected trailing bytes after NUL-terminated scheme_uri".to_owned(),
                });
            }
            Some(uri)
        } else {
            None
        };
        Ok(Self {
            full_header,
            scheme_type,
            scheme_version,
            scheme_uri,
        })
    }
}

impl WireDecode for SchemeTypeBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SchemeTypeBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if self.full_header.version != 0 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::SCHM,
                version: self.full_header.version,
            });
        }
        if let Some(uri) = &self.scheme_uri
            && uri.contains('\0')
        {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::SCHM,
                field: "scheme_uri",
                reason: "scheme_uri must not contain embedded NUL".to_owned(),
            });
        }
        let mut flags = self.full_header.flags;
        if self.scheme_uri.is_some() {
            flags |= 1;
        } else if flags & 1 != 0 {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::SCHM,
                field: "scheme_uri",
                reason: "flag 1 requires a NUL-terminated scheme URI".to_owned(),
            });
        }
        FullBoxHeader::new(0, flags).encode(writer)?;
        writer.write_slice(self.scheme_type.as_bytes());
        writer.write_u32_be(self.scheme_version);
        if let Some(uri) = &self.scheme_uri {
            writer.write_slice(uri.as_bytes());
            writer.write_u8(0);
        }
        Ok(())
    }
}

/// `TrackEncryptionBox` (`tenc` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "tenc", spec = media_standards::ISO_23001_7_2023, syntax = "8.2")]
#[wire_transient(
    reserved,
    domain = Reserved,
    doc = "First reserved byte before the pattern byte (written as 0)."
)]
#[wire_scope(
    pattern,
    doc = "1-byte bitfield holding reserved bits in version 0 or the 4-bit crypt and skip pattern counts in version 1."
)]
#[wire_transient(
    pattern_reserved,
    domain = Reserved,
    doc = "8-bit reserved pattern byte present in version 0 in place of crypt and skip block counts."
)]
#[wire_transient(
    constant_iv_size,
    domain = Numeric,
    doc = "Byte length of default_constant_iv, present only when default_is_protected is 1 and default_per_sample_iv_size is 0."
)]
pub struct TrackEncryptionBox {
    /// FullBox version and flags. Version 0 reserves the pattern byte, while version 1 enables 4-bit crypt and skip pattern fields.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Number of 16-byte blocks encrypted per pattern cycle, taken from the upper nibble in version 1 and zero in version 0.
    #[wire(domain = Numeric)]
    pub default_crypt_byte_block: u8,
    /// Number of 16-byte blocks left clear per pattern cycle, taken from the lower nibble in version 1 and zero in version 0.
    #[wire(domain = Numeric)]
    pub default_skip_byte_block: u8,
    /// Selects protected (1) or clear (0) samples by default. Protected samples with a per-sample IV size of zero use a constant IV.
    #[wire(domain = Flag)]
    pub default_is_protected: u8,
    /// Default per-sample initialization vector length in bytes (typically 0, 8, or 16). 0 with default_is_protected == 1 selects default_constant_iv.
    #[wire(domain = Numeric)]
    pub default_per_sample_iv_size: u8,
    /// 16-byte default content key identifier (KID) applied to protected samples in this track.
    #[wire(domain = Identifier, hex)]
    pub default_kid: [u8; 16],
    /// Constant initialization vector of length constant_iv_size, present only when default_is_protected is 1 and default_per_sample_iv_size is 0.
    #[wire(domain = Bytes)]
    pub default_constant_iv: Option<Bytes>,
}

impl WireInspect for TrackEncryptionBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version > 1 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::TENC,
                version: full_header.version,
            });
        }
        c.advance(f.reserved, 1)?;
        let (default_crypt_byte_block, default_skip_byte_block) = if full_header.version == 0 {
            c.msb_fields::<1, _, _, Mp4FormatError, _>(f.pattern, |b| {
                let _ = b.u8_bits(f.pattern_reserved, 8)?;
                Ok((0, 0))
            })?
        } else {
            c.msb_fields::<1, _, _, Mp4FormatError, _>(f.pattern, |b| {
                let crypt = b.u8_bits(f.default_crypt_byte_block, 4)?;
                let skip = b.u8_bits(f.default_skip_byte_block, 4)?;
                Ok((crypt, skip))
            })?
        };
        let default_is_protected = c.u8(f.default_is_protected)?;
        let default_per_sample_iv_size = c.u8(f.default_per_sample_iv_size)?;
        let default_kid = c.array::<16>(f.default_kid)?;
        let default_constant_iv = if default_is_protected == 1 && default_per_sample_iv_size == 0 {
            let sz = usize::from(c.u8(f.constant_iv_size)?);
            if c.remaining() < sz {
                return Err(Mp4FormatError::BoxTruncated {
                    box_type: FourCC::TENC,
                    expected: sz as u64,
                    actual: c.remaining() as u64,
                });
            }
            Some(c.bytes(f.default_constant_iv, sz)?)
        } else {
            None
        };
        Ok(Self {
            full_header,
            default_crypt_byte_block,
            default_skip_byte_block,
            default_is_protected,
            default_per_sample_iv_size,
            default_kid,
            default_constant_iv,
        })
    }
}

impl WireDecode for TrackEncryptionBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for TrackEncryptionBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if self.full_header.version > 1 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::TENC,
                version: self.full_header.version,
            });
        }
        if self.default_crypt_byte_block > 15 || self.default_skip_byte_block > 15 {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::TENC,
                field: "pattern",
                reason: "default_crypt_byte_block and default_skip_byte_block must be <= 15"
                    .to_owned(),
            });
        }
        let version = u8::from(
            self.full_header.version >= 1
                || self.default_crypt_byte_block != 0
                || self.default_skip_byte_block != 0,
        );
        FullBoxHeader::new(version, self.full_header.flags).encode(writer)?;
        writer.write_u8(0);
        if version == 0 {
            writer.write_u8(0);
        } else {
            let pat = ((self.default_crypt_byte_block & 0x0F) << 4)
                | (self.default_skip_byte_block & 0x0F);
            writer.write_u8(pat);
        }
        writer.write_u8(self.default_is_protected);
        writer.write_u8(self.default_per_sample_iv_size);
        writer.write_slice(&self.default_kid);
        if self.default_is_protected == 1 && self.default_per_sample_iv_size == 0 {
            let iv = self.default_constant_iv.as_deref().unwrap_or(&[]);
            let len = u8::try_from(iv.len())
                .map_err(|_| Mp4FormatError::SizeOverflow("tenc constant_iv_size"))?;
            writer.write_u8(len);
            writer.write_slice(iv);
        }
        Ok(())
    }
}

/// `SchemeInformationBox` (`schi`).
#[derive(Debug, Default, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "schi", spec = media_standards::ISO_14496_12_2026, syntax = "13.4.7.2")]
#[wire_scope(
    child_box,
    doc = "Indexed child box entry parsed sequentially inside schi."
)]
#[wire_scope(
    box_header,
    doc = "Standard box header delimiting a child box inside schi."
)]
#[wire_scope(
    box_payload,
    doc = "Bounded payload byte range of a child box inside schi."
)]
pub struct SchemeInformationBox {
    /// Optional TrackEncryptionBox (tenc) carrying default track encryption parameters.
    #[wire(domain = Structure)]
    pub tenc: Option<TrackEncryptionBox>,
    /// Additional or unrecognized child boxes inside schi preserved as raw headers and payloads.
    #[wire(domain = Opaque)]
    pub children: Vec<RawBox>,
}

impl WireInspect for SchemeInformationBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut tenc = None;
        let mut children = Vec::new();
        decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
            if hdr.box_type == FourCC::TENC && tenc.is_none() {
                let parsed = sub.scope(f.tenc, TrackEncryptionBox::decode_wire)?;
                finish_exact_sub(sub)?;
                tenc = Some(parsed);
            } else {
                let payload = sub.remaining_bytes(f.children);
                children.push(RawBox {
                    header: hdr,
                    payload,
                });
            }
            Ok(())
        })?;
        Ok(Self { tenc, children })
    }
}

impl WireDecode for SchemeInformationBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SchemeInformationBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.transaction(|writer| {
            if let Some(tenc) = &self.tenc {
                writer.write_slice(&encode_box(FourCC::TENC, tenc)?);
            }
            for raw in &self.children {
                writer.write_slice(&raw.encode_to_bytes()?);
            }
            Ok(())
        })
    }
}

/// `ProtectionSchemeInfoBox` (`sinf`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sinf", spec = media_standards::ISO_14496_12_2026, syntax = "13.4.2.2")]
#[wire_scope(
    child_box,
    doc = "Indexed child box entry parsed sequentially inside sinf."
)]
#[wire_scope(
    box_header,
    doc = "Standard box header delimiting a child box inside sinf."
)]
#[wire_scope(
    box_payload,
    doc = "Bounded payload byte range of a child box inside sinf."
)]
pub struct ProtectionSchemeInfoBox {
    /// Required OriginalFormatBox (frma) recording the original unprotected sample entry FourCC.
    #[wire(domain = Structure)]
    pub frma: OriginalFormatBox,
    /// Scheme type, version and optional URI. Present together with schi for scheme signalling.
    #[wire(domain = Structure)]
    pub schm: Option<SchemeTypeBox>,
    /// Scheme-specific children such as tenc. Present together with schm for scheme signalling.
    #[wire(domain = Structure)]
    pub schi: Option<SchemeInformationBox>,
    /// Additional or unrecognized child boxes inside sinf preserved as raw headers and payloads.
    #[wire(domain = Opaque)]
    pub children: Vec<RawBox>,
}

impl ProtectionSchemeInfoBox {
    // Sample entry protection may instead use IPMP, in which case both boxes are absent.
    fn check_scheme_pair(&self) -> Mp4FormatResult<()> {
        match (&self.schm, &self.schi) {
            (Some(_), None) => Err(Mp4FormatError::MissingRequiredBox {
                parent: FourCC::SINF,
                child: FourCC::SCHI,
            }),
            (None, Some(_)) => Err(Mp4FormatError::MissingRequiredBox {
                parent: FourCC::SINF,
                child: FourCC::SCHM,
            }),
            _ => Ok(()),
        }
    }
}

impl WireInspect for ProtectionSchemeInfoBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut frma = None;
        let mut schm = None;
        let mut schi = None;
        let mut children = Vec::new();
        decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
            let t = hdr.box_type;
            if t == FourCC::FRMA && frma.is_none() {
                let parsed = sub.scope(f.frma, OriginalFormatBox::decode_wire)?;
                finish_exact_sub(sub)?;
                frma = Some(parsed);
            } else if t == FourCC::SCHM && schm.is_none() {
                let parsed = sub.scope(f.schm, SchemeTypeBox::decode_wire)?;
                finish_exact_sub(sub)?;
                schm = Some(parsed);
            } else if t == FourCC::SCHI && schi.is_none() {
                let parsed = sub.scope(f.schi, SchemeInformationBox::decode_wire)?;
                finish_exact_sub(sub)?;
                schi = Some(parsed);
            } else {
                let payload = sub.remaining_bytes(f.children);
                children.push(RawBox {
                    header: hdr,
                    payload,
                });
            }
            Ok(())
        })?;
        let frma = frma.ok_or(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::SINF,
            child: FourCC::FRMA,
        })?;
        let protection = Self {
            frma,
            schm,
            schi,
            children,
        };
        protection.check_scheme_pair()?;
        Ok(protection)
    }
}

impl WireDecode for ProtectionSchemeInfoBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for ProtectionSchemeInfoBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.check_scheme_pair()?;
        writer.transaction(|w| {
            w.write_slice(&encode_box(FourCC::FRMA, &self.frma)?);
            if let Some(schm) = &self.schm {
                w.write_slice(&encode_box(FourCC::SCHM, schm)?);
            }
            if let Some(schi) = &self.schi {
                w.write_slice(&encode_box(FourCC::SCHI, schi)?);
            }
            for raw in &self.children {
                w.write_slice(&raw.encode_to_bytes()?);
            }
            Ok(())
        })
    }
}

/// `SampleAuxiliaryInformationSizesBox` (`saiz` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "saiz", spec = media_standards::ISO_14496_12_2026, syntax = "8.7.8.2")]
pub struct SampleAuxiliaryInformationSizesBox {
    /// FullBox versions 0, 1 and 2 select 8-, 16- and 32-bit sizes respectively. Bit 0 (0x000001) indicates aux_info_type and aux_info_type_parameter are present.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Optional FourCC identifying the sample auxiliary information type, present when flags bit 0 (0x000001) is set.
    #[wire(values = AuxiliaryInfoType, fourcc)]
    pub aux_info_type: Option<FourCC>,
    /// Qualifier defined by aux_info_type. The pair identifies an auxiliary stream when flags bit 0 is set.
    #[wire(domain = Contextual)]
    pub aux_info_type_parameter: Option<u32>,
    /// Uniform auxiliary information size in bytes per sample, or 0 when per-sample sizes are listed in sample_info_sizes.
    #[wire(domain = Numeric)]
    pub default_sample_info_size: u32,
    /// Number of samples described by this box, and the entry count of sample_info_sizes when default_sample_info_size is 0.
    #[wire(domain = Numeric)]
    pub sample_count: u32,
    /// Per-sample auxiliary information sizes in bytes, indexed by sample order, present only when default_sample_info_size is 0.
    #[wire(domain = Numeric)]
    pub sample_info_sizes: Vec<u32>,
}

fn saiz_version(version: u8) -> Mp4FormatResult<u8> {
    match version {
        0..=2 => Ok(version),
        _ => Err(Mp4FormatError::UnsupportedVersion {
            box_type: FourCC::SAIZ,
            version,
        }),
    }
}

impl WireInspect for SampleAuxiliaryInformationSizesBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| {
            FullBoxHeader::decode_checked(c, saiz_version)
        })?;
        let (aux_info_type, aux_info_type_parameter) = if (full_header.flags & 1) != 0 {
            (
                Some(FourCC::from_be_u32(c.u32_be(f.aux_info_type)?)),
                Some(c.u32_be(f.aux_info_type_parameter)?),
            )
        } else {
            (None, None)
        };
        let default_sample_info_size = match full_header.version {
            0 => u32::from(c.u8(f.default_sample_info_size)?),
            1 => u32::from(c.u16_be(f.default_sample_info_size)?),
            _ => c.u32_be(f.default_sample_info_size)?,
        };
        let sample_count = c.u32_be(f.sample_count)?;
        let mut sample_info_sizes = Vec::new();
        if default_sample_info_size == 0 {
            let cnt = sample_count as usize;
            let expected = cnt
                .checked_mul(1usize << full_header.version)
                .ok_or(Mp4FormatError::SizeOverflow("saiz sizes"))?;
            if c.remaining() < expected {
                return Err(Mp4FormatError::BoxTruncated {
                    box_type: FourCC::SAIZ,
                    expected: expected as u64,
                    actual: c.remaining() as u64,
                });
            }
            sample_info_sizes = c.table_entries(f.sample_info_sizes, cnt, |ec, idx| {
                Ok::<_, Mp4FormatError>(match full_header.version {
                    0 => u32::from(ec.u8_indexed(f.sample_info_sizes, idx)?),
                    1 => u32::from(ec.u16_be_indexed(f.sample_info_sizes, idx)?),
                    _ => ec.u32_be_indexed(f.sample_info_sizes, idx)?,
                })
            })?;
        }
        Ok(Self {
            full_header,
            aux_info_type,
            aux_info_type_parameter,
            default_sample_info_size,
            sample_count,
            sample_info_sizes,
        })
    }
}

impl WireDecode for SampleAuxiliaryInformationSizesBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SampleAuxiliaryInformationSizesBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let version = saiz_version(self.full_header.version)?;
        let mut flags = self.full_header.flags;
        let aux_fields = match (self.aux_info_type, self.aux_info_type_parameter) {
            (Some(t), Some(p)) => {
                flags |= 1;
                Some((t, p))
            }
            (None, None) if (flags & 1) == 0 => None,
            _ => {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::SAIZ,
                    field: "aux_info_type",
                    reason: "aux_info_type, aux_info_type_parameter, and flags bit 0 must agree"
                        .to_owned(),
                });
            }
        };
        let expected = if self.default_sample_info_size == 0 {
            self.sample_count as usize
        } else {
            0
        };
        if self.sample_info_sizes.len() != expected {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::SAIZ,
                field: "sample_info_sizes",
                reason: format!(
                    "expected {expected} sizes, got {}",
                    self.sample_info_sizes.len()
                ),
            });
        }
        let width = 1usize << version;
        let write_size = |w: &mut ByteWriter<'_>, value: u32, field| {
            let bytes = value.to_be_bytes();
            let (high, low) = bytes.split_at(4 - width);
            if high.iter().any(|&byte| byte != 0) {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::SAIZ,
                    field,
                    reason: format!(
                        "size {value} exceeds the {width}-byte field in version {version}"
                    ),
                });
            }
            w.write_slice(low);
            Ok(())
        };
        writer.transaction(|w| {
            FullBoxHeader::new(version, flags).encode(w)?;
            if let Some((aux_type, aux_param)) = aux_fields {
                w.write_slice(aux_type.as_bytes());
                w.write_u32_be(aux_param);
            }
            write_size(w, self.default_sample_info_size, "default_sample_info_size")?;
            w.write_u32_be(self.sample_count);
            for &size in &self.sample_info_sizes {
                write_size(w, size, "sample_info_sizes")?;
            }
            Ok(())
        })
    }
}

/// `SampleAuxiliaryInformationOffsetsBox` (`saio` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "saio", spec = media_standards::ISO_14496_12_2026, syntax = "8.7.9.2")]
#[wire_transient(
    entry_count,
    domain = Numeric,
    doc = "Number of offset entries in offsets (1 for contiguous auxiliary data, or one per chunk or track run)."
)]
pub struct SampleAuxiliaryInformationOffsetsBox {
    /// FullBox version and flags. Version 0 uses 32-bit offsets and version 1 uses 64-bit offsets, while bit 0 (0x000001) enables aux_info_type fields.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Optional FourCC identifying the sample auxiliary information type, present when flags bit 0 (0x000001) is set.
    #[wire(values = AuxiliaryInfoType, fourcc)]
    pub aux_info_type: Option<FourCC>,
    /// Qualifier defined by aux_info_type. The pair identifies an auxiliary stream when flags bit 0 is set.
    #[wire(domain = Contextual)]
    pub aux_info_type_parameter: Option<u32>,
    /// Byte offsets to sample auxiliary information blocks (32-bit in v0, 64-bit in v1), file-relative in moov or relative to the fragment base data offset in traf.
    #[wire(domain = Numeric)]
    pub offsets: Vec<u64>,
}

impl WireInspect for SampleAuxiliaryInformationOffsetsBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version > 1 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::SAIO,
                version: full_header.version,
            });
        }
        let (aux_info_type, aux_info_type_parameter) = if (full_header.flags & 1) != 0 {
            (
                Some(FourCC::from_be_u32(c.u32_be(f.aux_info_type)?)),
                Some(c.u32_be(f.aux_info_type_parameter)?),
            )
        } else {
            (None, None)
        };
        let count = c.u32_be(f.entry_count)? as usize;
        let elem_size = if full_header.version == 0 {
            4usize
        } else {
            8usize
        };
        let expected = count
            .checked_mul(elem_size)
            .ok_or(Mp4FormatError::SizeOverflow("saio offsets"))?;
        if c.remaining() < expected {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::SAIO,
                expected: expected as u64,
                actual: c.remaining() as u64,
            });
        }
        let offsets = c.table_entries(f.offsets, count, |ec, idx| {
            Ok::<_, Mp4FormatError>(if full_header.version == 0 {
                u64::from(ec.u32_be_indexed(f.offsets, idx)?)
            } else {
                ec.u64_be_indexed(f.offsets, idx)?
            })
        })?;
        Ok(Self {
            full_header,
            aux_info_type,
            aux_info_type_parameter,
            offsets,
        })
    }
}

impl WireDecode for SampleAuxiliaryInformationOffsetsBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SampleAuxiliaryInformationOffsetsBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if self.full_header.version > 1 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::SAIO,
                version: self.full_header.version,
            });
        }
        let count = u32::try_from(self.offsets.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("saio entry count"))?;
        let mut flags = self.full_header.flags;
        let aux_fields = match (self.aux_info_type, self.aux_info_type_parameter) {
            (Some(t), Some(p)) => {
                flags |= 1;
                Some((t, p))
            }
            (None, None) if (flags & 1) == 0 => None,
            _ => {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::SAIO,
                    field: "aux_info_type",
                    reason: "aux_info_type, aux_info_type_parameter, and flags bit 0 must agree"
                        .to_owned(),
                });
            }
        };
        let version = u8::from(
            self.full_header.version >= 1 || self.offsets.iter().any(|&o| o > u64::from(u32::MAX)),
        );
        FullBoxHeader::new(version, flags).encode(writer)?;
        if let Some((aux_type, aux_param)) = aux_fields {
            writer.write_slice(aux_type.as_bytes());
            writer.write_u32_be(aux_param);
        }
        writer.write_u32_be(count);
        for &off in &self.offsets {
            if version == 0 {
                writer.write_u32_be(off as u32);
            } else {
                writer.write_u64_be(off);
            }
        }
        Ok(())
    }
}

/// Subsample clear/protected byte counts inside `SampleEncryptionBox` (`senc`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleEncryptionSubsample {
    pub bytes_of_clear_data: u16,
    pub bytes_of_protected_data: u32,
}

/// Per-sample IV and optional subsample map decoded from `SampleEncryptionBox` (`senc`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampleEncryptionEntry {
    pub iv: Bytes,
    pub subsamples: Vec<SampleEncryptionSubsample>,
}

/// `SampleEncryptionBox` (`senc` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "senc", spec = media_standards::ISO_23001_7_2023, syntax = "7.2")]
#[wire_scope(
    entries,
    doc = "Per-sample encryption entries decoded with the track IV size."
)]
pub struct SampleEncryptionBox {
    /// FullBox version (must be 0) and flags. Bit 1 (0x000002) indicates per-sample subsample encryption tables follow each IV in payload.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Number of per-sample encryption entries packed sequentially inside payload.
    #[wire(domain = Numeric)]
    pub sample_count: u32,
    /// The track's tenc per-sample IV size delimits the entries. With that context the IVs and optional subsample tables are decoded, otherwise the payload is retained together.
    #[wire(domain = Contextual)]
    pub payload: Bytes,
}

impl SampleEncryptionBox {
    pub const USE_SUBSAMPLE_ENCRYPTION_FLAG: u32 = 0x0000_0002;

    #[inline]
    pub fn uses_subsamples(&self) -> bool {
        (self.full_header.flags & Self::USE_SUBSAMPLE_ENCRYPTION_FLAG) != 0
    }

    /// Encode `senc` from strongly-typed per-sample IV + subsample entries.
    pub fn from_entries(
        use_subsamples: bool,
        entries: &[SampleEncryptionEntry],
    ) -> Mp4FormatResult<Self> {
        if let Some(first) = entries.first() {
            let iv_len = first.iv.len();
            if !matches!(iv_len, 0 | 8 | 16) {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::SENC,
                    field: "iv",
                    reason: format!("invalid senc IV length {iv_len}, expected 0, 8, or 16"),
                });
            }
            if iv_len == 0 && !use_subsamples {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::SENC,
                    field: "iv",
                    reason: "0-byte IV senc entries require use_subsamples == true".to_owned(),
                });
            }
            if entries.iter().any(|e| e.iv.len() != iv_len) {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::SENC,
                    field: "iv",
                    reason: "all senc entries must have identical IV length".to_owned(),
                });
            }
        }
        let sample_count = u32::try_from(entries.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("senc sample_count"))?;
        let mut buf = BytesMut::new();
        {
            let mut w = ByteWriter::new(&mut buf);
            for e in entries {
                w.write_slice(&e.iv);
                if use_subsamples {
                    let sub_count = u16::try_from(e.subsamples.len())
                        .map_err(|_| Mp4FormatError::SizeOverflow("senc subsample count"))?;
                    w.write_u16_be(sub_count);
                    for s in &e.subsamples {
                        w.write_u16_be(s.bytes_of_clear_data);
                        w.write_u32_be(s.bytes_of_protected_data);
                    }
                }
            }
        }
        Ok(Self {
            full_header: FullBoxHeader::new(
                0,
                if use_subsamples {
                    Self::USE_SUBSAMPLE_ENCRYPTION_FLAG
                } else {
                    0
                },
            ),
            sample_count,
            payload: buf.freeze(),
        })
    }

    /// Parse per-sample IVs and subsamples given the track's `per_sample_iv_size` (typically from `tenc`).
    pub fn parse_entries(&self, iv_size: u8) -> Mp4FormatResult<Vec<SampleEncryptionEntry>> {
        Self::validate_iv_size(iv_size)?;
        let mut reader = ByteReader::from_bytes(self.payload.clone());
        let use_subsamples = self.uses_subsamples();
        Self::validate_entries_layout(
            self.sample_count,
            iv_size,
            use_subsamples,
            reader.remaining(),
        )?;
        let count = self.sample_count as usize;
        let mut entries = Vec::with_capacity(count.min(1024));
        for _ in 0..self.sample_count {
            let iv = reader.read_bytes(usize::from(iv_size))?;
            let mut subsamples = Vec::new();
            if use_subsamples {
                let sub_count = usize::from(reader.read_u16_be()?);
                let expected = sub_count
                    .checked_mul(6)
                    .ok_or(Mp4FormatError::SizeOverflow("senc subsamples"))?;
                if reader.remaining() < expected {
                    return Err(Mp4FormatError::BoxTruncated {
                        box_type: FourCC::SENC,
                        expected: expected as u64,
                        actual: reader.remaining() as u64,
                    });
                }
                subsamples.reserve(sub_count);
                for _ in 0..sub_count {
                    subsamples.push(SampleEncryptionSubsample {
                        bytes_of_clear_data: reader.read_u16_be()?,
                        bytes_of_protected_data: reader.read_u32_be()?,
                    });
                }
            }
            entries.push(SampleEncryptionEntry { iv, subsamples });
        }
        if reader.has_remaining() {
            return Err(WireCodecError::TrailingBytes(reader.remaining()).into());
        }
        Ok(entries)
    }

    fn validate_iv_size(iv_size: u8) -> Mp4FormatResult<()> {
        if !matches!(iv_size, 0 | 8 | 16) {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::SENC,
                field: "iv_size",
                reason: format!("invalid per_sample_iv_size {iv_size}, expected 0, 8, or 16"),
            });
        }
        Ok(())
    }

    fn validate_entries_layout(
        sample_count: u32,
        iv_size: u8,
        use_subsamples: bool,
        remaining: usize,
    ) -> Mp4FormatResult<()> {
        let min_entry_bytes = usize::from(iv_size) + if use_subsamples { 2 } else { 0 };
        let count = sample_count as usize;
        if min_entry_bytes == 0 {
            if count > 0 {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::SENC,
                    field: "sample_count",
                    reason:
                        "senc entries cannot have 0-byte IV without subsamples when sample_count > 0"
                            .to_owned(),
                });
            }
        } else {
            let min_total = count
                .checked_mul(min_entry_bytes)
                .ok_or(Mp4FormatError::SizeOverflow("senc entries"))?;
            if remaining < min_total {
                return Err(Mp4FormatError::BoxTruncated {
                    box_type: FourCC::SENC,
                    expected: min_total as u64,
                    actual: remaining as u64,
                });
            }
        }
        Ok(())
    }
}

impl WireInspect for SampleEncryptionBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version != 0 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::SENC,
                version: full_header.version,
            });
        }
        let sample_count = c.u32_be(f.sample_count)?;
        let payload = c.remaining_bytes(f.payload);
        Ok(Self {
            full_header,
            sample_count,
            payload,
        })
    }
}

impl WireDecode for SampleEncryptionBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

/// Per-subsample clear and protected byte counts inside a `senc` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "senc_subsample", spec = media_standards::ISO_23001_7_2023, syntax = "7.2")]
pub struct SencSubsampleInspect {
    /// Count of leading unencrypted bytes in this subsample.
    #[wire(domain = Numeric)]
    pub bytes_of_clear_data: u16,
    /// Count of trailing encrypted bytes in this subsample.
    #[wire(domain = Numeric)]
    pub bytes_of_protected_data: u32,
}

/// Per-sample IV and subsample table inside a `senc` box payload.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "senc_entry", spec = media_standards::ISO_23001_7_2023, syntax = "7.2")]
#[wire_transient(
    subsample_count,
    domain = Numeric,
    doc = "Number of subsample encryption records following the initialization vector."
)]
pub struct SencEntryInspect {
    /// Per-sample initialization vector bytes (0, 8, or 16 bytes according to track encryption defaults).
    #[wire(domain = Bytes, hex)]
    pub iv: Bytes,
    /// Clear and protected byte-count pairs dividing the sample payload.
    #[wire(domain = Structure)]
    pub subsamples: Vec<SencSubsampleInspect>,
}

/// Inspect `senc` box payload using the track's `per_sample_iv_size` (`0`, `8`, or `16`).
impl WireInspectWith<u8> for SampleEncryptionBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, iv_size: u8) -> Result<Self, Self::Error> {
        Self::validate_iv_size(iv_size)?;
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version != 0 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::SENC,
                version: full_header.version,
            });
        }
        let sample_count = c.u32_be(f.sample_count)?;
        let use_subsamples = (full_header.flags & Self::USE_SUBSAMPLE_ENCRYPTION_FLAG) != 0;
        let payload = c.sub_bytes(f.payload, c.remaining(), |sub| {
            Self::validate_entries_layout(sample_count, iv_size, use_subsamples, sub.remaining())?;
            let mut raw_buf = vec![0u8; sub.remaining()];
            let peeked = sub.peek_up_to(&mut raw_buf);
            let raw = Bytes::copy_from_slice(&raw_buf[..peeked]);
            let ef = &SencEntryInspect::F;
            let sf = &SencSubsampleInspect::F;
            for i in 0..sample_count {
                sub.scope_indexed(f.entries, i, |ec| {
                    if iv_size > 0 {
                        let _ = ec.bytes(ef.iv, usize::from(iv_size))?;
                    }
                    if use_subsamples {
                        let sub_count = usize::from(ec.u16_be(ef.subsample_count)?);
                        for j in 0..sub_count {
                            ec.scope_indexed(ef.subsamples, j as u32, |sc| {
                                let _ = sc.u16_be(sf.bytes_of_clear_data)?;
                                let _ = sc.u32_be(sf.bytes_of_protected_data)?;
                                Ok::<_, Mp4FormatError>(())
                            })?;
                        }
                    }
                    Ok::<_, Mp4FormatError>(())
                })?;
            }
            if sub.has_remaining() {
                return Err(WireCodecError::TrailingBytes(sub.remaining()).into());
            }
            Ok::<_, Mp4FormatError>(raw)
        })?;
        Ok(Self {
            full_header,
            sample_count,
            payload,
        })
    }
}

impl WireEncode for SampleEncryptionBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.full_header.encode(writer)?;
        writer.write_u32_be(self.sample_count);
        writer.write_slice(&self.payload);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use wire_codec::{BitHit, NodeStatus, SyntaxValue};

    use super::*;

    #[test]
    fn auxiliary_info_types_are_independent_of_protection_schemes() {
        let auxiliary = SampleAuxiliaryInformationSizesBox::inspect_slice(
            b"\0\0\0\x01stai\0\0\0\0\x08\0\0\0\x01",
        );
        assert!(auxiliary.is_ok());
        let aux = auxiliary.tree.find_by_path("aux_info_type").unwrap();
        assert_eq!(aux.value_info().unwrap().label, "stai");
        let raw = b"\0\0\0\x01cenc\0\0\0\0\0\0\0\x01\0\0\0\x20";
        let report = SampleAuxiliaryInformationOffsetsBox::inspect_slice(raw);
        let offsets = report.parsed.unwrap();
        assert_eq!(
            offsets,
            SampleAuxiliaryInformationOffsetsBox::decode_exact(raw.as_slice()).unwrap()
        );
        assert_eq!(offsets.aux_info_type, Some(FourCC::CENC));
        assert_eq!(offsets.aux_info_type_parameter, Some(0));
        assert_eq!(offsets.offsets, [32]);
        let offset_type = report.tree.find_by_path("aux_info_type").unwrap();
        assert_eq!(offset_type.span.byte_range(), 4..8);
        assert_eq!(offset_type.value_info().unwrap().label, "cenc");

        let scheme = SchemeTypeBox::inspect_slice(b"\0\0\0\0cenc\0\x01\0\0");
        assert!(scheme.is_ok());
        let kind = scheme.tree.find_by_path("scheme_type").unwrap();
        assert_eq!(kind.value_info().unwrap().label, "cenc");
        let schemes = kind.desc.semantics.values.unwrap();
        assert!(
            schemes
                .lookup(u32::from_be_bytes(*b"stai").into())
                .is_none()
        );
        let types = aux.desc.semantics.values.unwrap();
        assert_eq!(offset_type.desc.semantics.values, Some(types));
        assert_ne!(types.name, schemes.name);
    }

    #[test]
    fn scheme_signalling_needs_both_boxes_or_neither() {
        let frma = b"\0\0\0\x0cfrmaavc1".as_slice();
        let schm = b"\0\0\0\x14schm\0\0\0\0cenc\0\x01\0\0".as_slice();
        let schi = b"\0\0\0\x08schi".as_slice();
        let complete = [frma, schm, schi].concat();
        let report = ProtectionSchemeInfoBox::inspect_slice(&complete);
        let pair = ProtectionSchemeInfoBox::decode_exact(complete.as_slice()).unwrap();
        assert_eq!(report.parsed.unwrap(), pair);
        assert_eq!(pair.encode_to_bytes().unwrap().as_ref(), complete);
        let original = ProtectionSchemeInfoBox::decode_exact(frma).unwrap();
        assert_eq!(original.encode_to_bytes().unwrap().as_ref(), frma);
        for (only, missing) in [(schm, FourCC::SCHI), (schi, FourCC::SCHM)] {
            let raw = [frma, only].concat();
            let mut incomplete = pair.clone();
            if missing == FourCC::SCHI {
                incomplete.schi = None;
            } else {
                incomplete.schm = None;
            }
            let mut prefix = BytesMut::from(&b"prefix"[..]);
            let report = ProtectionSchemeInfoBox::inspect_slice(&raw);
            assert_eq!(
                report
                    .tree
                    .find_by_path("child_box[0].box_payload.frma.data_format")
                    .unwrap()
                    .span
                    .byte_range(),
                8..12
            );
            for error in [
                ProtectionSchemeInfoBox::decode_exact(raw.as_slice()).unwrap_err(),
                report.parsed.unwrap_err(),
                incomplete
                    .encode(&mut ByteWriter::new(&mut prefix))
                    .unwrap_err(),
            ] {
                assert!(
                    matches!(error, Mp4FormatError::MissingRequiredBox { parent: FourCC::SINF, child } if child == missing)
                );
            }
            assert_eq!(prefix.as_ref(), b"prefix");
        }
    }

    #[test]
    fn scheme_uri_is_a_required_terminated_string_when_signalled() {
        let raw = b"\0\0\0\x01cenc\0\x01\0\0info\0";
        let report = SchemeTypeBox::inspect_slice(raw);
        let mut parsed = SchemeTypeBox::decode_exact(&raw[..]).unwrap();
        assert_eq!(report.parsed.unwrap(), parsed);
        assert_eq!(parsed.encode_to_bytes().unwrap().as_ref(), raw);
        assert_eq!(
            report
                .tree
                .find_by_path("scheme_uri")
                .unwrap()
                .span
                .byte_range(),
            12..17
        );
        parsed.scheme_uri = None;
        for error in [
            SchemeTypeBox::decode_exact(&raw[..12]).unwrap_err(),
            SchemeTypeBox::inspect_slice(&raw[..16]).parsed.unwrap_err(),
            parsed.encode_to_bytes().unwrap_err(),
        ] {
            assert!(matches!(
                error,
                Mp4FormatError::InvalidField {
                    box_type: FourCC::SCHM,
                    field: "scheme_uri",
                    ..
                }
            ));
        }
        let invalid = SchemeTypeBox::inspect_slice(b"\0\0\0\x01cenc\0\x01\0\0\xff\0");
        assert!(matches!(
            invalid.parsed,
            Err(Mp4FormatError::InvalidUtf8 {
                field: "scheme_uri",
                ..
            })
        ));
        assert_eq!(
            invalid.tree.find_by_path("scheme_uri").unwrap().status,
            NodeStatus::Invalid
        );
    }

    #[test]
    fn saiz_versions_select_the_same_width_for_default_and_per_sample_sizes() {
        for (version, size_bytes, value) in [
            (0u8, &[0xfe][..], 254u32),
            (1, &[0x12, 0x34][..], 0x1234),
            (2, &[0x89, 0xab, 0xcd, 0xef][..], 0x89ab_cdef),
        ] {
            for uniform in [true, false] {
                // The auxiliary type and parameter precede both size layouts.
                let mut raw = vec![version, 0, 0, 1, b'a', b'u', b'x', b'1', 0, 0, 0, 7];
                if uniform {
                    raw.extend_from_slice(size_bytes);
                } else {
                    raw.resize(raw.len() + size_bytes.len(), 0);
                }
                raw.extend_from_slice(&2u32.to_be_bytes());
                if !uniform {
                    raw.extend_from_slice(size_bytes);
                    raw.extend_from_slice(size_bytes);
                }
                let report = SampleAuxiliaryInformationSizesBox::inspect_slice(&raw);
                let sizes =
                    SampleAuxiliaryInformationSizesBox::decode_exact(raw.as_slice()).unwrap();
                assert_eq!(report.parsed.unwrap(), sizes);
                assert_eq!(sizes.sample_count, 2);
                assert_eq!(sizes.aux_info_type_parameter, Some(7));
                assert_eq!(sizes.encode_to_bytes().unwrap().as_ref(), raw);
                let path = if uniform {
                    "default_sample_info_size"
                } else {
                    "sample_info_sizes[1]"
                };
                let start = if uniform {
                    12
                } else {
                    16 + 2 * size_bytes.len()
                };
                let node = report.tree.find_by_path(path).unwrap();
                assert_eq!(node.span.byte_range(), start..start + size_bytes.len());
                assert_eq!(node.value, SyntaxValue::UInt(u64::from(value)));
                assert_eq!(
                    report.tree.node_at_bit(node.span.start),
                    BitHit::Node(node.id)
                );
                if !uniform {
                    assert_eq!(sizes.sample_info_sizes, [value, value]);
                    raw.pop();
                    let short = SampleAuxiliaryInformationSizesBox::inspect_slice(&raw);
                    assert_eq!(
                        short.tree.find_by_path("sample_count").unwrap().value,
                        SyntaxValue::UInt(2)
                    );
                    for error in [
                        short.parsed.unwrap_err(),
                        SampleAuxiliaryInformationSizesBox::decode_exact(raw.as_slice())
                            .unwrap_err(),
                    ] {
                        assert!(
                            matches!(error, Mp4FormatError::BoxTruncated { box_type: FourCC::SAIZ, expected, actual }
                            if expected == 2 * size_bytes.len() as u64 && actual + 1 == expected)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn saiz_rejects_unrepresentable_sizes_without_partial_output() {
        for (version, too_large) in [(0, 256), (1, 65536)] {
            let mut sizes = SampleAuxiliaryInformationSizesBox {
                full_header: FullBoxHeader::new(version, 0),
                aux_info_type: None,
                aux_info_type_parameter: None,
                default_sample_info_size: 0,
                sample_count: 2,
                sample_info_sizes: vec![1, too_large],
            };
            let mut out = BytesMut::from(&b"prefix"[..]);
            for path in ["sample_info_sizes", "default_sample_info_size"] {
                let error = sizes.encode(&mut ByteWriter::new(&mut out)).unwrap_err();
                assert!(
                    matches!(error, Mp4FormatError::InvalidField { box_type: FourCC::SAIZ, field, .. } if field == path)
                );
                assert_eq!(out.as_ref(), b"prefix");
                sizes.default_sample_info_size = too_large;
                sizes.sample_info_sizes.clear();
            }
        }
        let report = SampleAuxiliaryInformationSizesBox::inspect_slice(&[3, 0, 0, 0]);
        assert!(matches!(
            report.parsed,
            Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::SAIZ,
                version: 3
            })
        ));
        assert_eq!(
            report
                .tree
                .find_by_path("full_header.version")
                .unwrap()
                .status,
            NodeStatus::Invalid
        );
    }

    #[test]
    fn senc_rejects_zero_entry_size_or_truncated_count_before_looping() {
        // 16-byte crafted `senc` box: 8-byte header + full_header(0) + sample_count(u32::MAX).
        let crafted = [
            0, 0, 0, 16, b's', b'e', b'n', b'c', 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff,
        ];
        let body = Bytes::copy_from_slice(&crafted[8..]);

        let parsed = SampleEncryptionBox::decode_exact(body.clone()).unwrap();
        assert!(matches!(
            parsed.parse_entries(0),
            Err(Mp4FormatError::InvalidField {
                box_type: FourCC::SENC,
                field: "sample_count",
                ..
            })
        ));
        let report_zero = SampleEncryptionBox::inspect_bytes_with(body.clone(), 0);
        assert!(matches!(
            report_zero.parsed,
            Err(Mp4FormatError::InvalidField {
                box_type: FourCC::SENC,
                field: "sample_count",
                ..
            })
        ));
        assert!(matches!(
            SampleEncryptionBox::decode_wire_with(&mut ByteReader::from_bytes(body.clone()), 0),
            Err(Mp4FormatError::InvalidField {
                box_type: FourCC::SENC,
                field: "sample_count",
                ..
            })
        ));
        assert_eq!(
            report_zero.tree.find_by_path("sample_count").unwrap().value,
            SyntaxValue::UInt(u64::from(u32::MAX))
        );
        assert!(
            report_zero
                .tree
                .find_by_path("payload.entries[0]")
                .is_none()
        );

        let report_eight = SampleEncryptionBox::inspect_bytes_with(body.clone(), 8);
        assert!(matches!(
            report_eight.parsed,
            Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::SENC,
                expected,
                actual: 0,
            }) if expected == u64::from(u32::MAX) * 8
        ));
        assert!(matches!(
            SampleEncryptionBox::decode_wire_with(&mut ByteReader::from_bytes(body), 8),
            Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::SENC,
                expected,
                actual: 0,
            }) if expected == u64::from(u32::MAX) * 8
        ));
        assert!(matches!(
            parsed.parse_entries(8),
            Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::SENC,
                expected,
                actual: 0,
            }) if expected == u64::from(u32::MAX) * 8
        ));
    }
}
