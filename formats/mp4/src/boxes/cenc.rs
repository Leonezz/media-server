use std::borrow::Cow;

use bytes::{Buf, Bytes, BytesMut};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, SyntaxValue, WireCodecError,
    WireDecode, WireEncode, WireInspect, WireSchema,
};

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
    doc = "Number of 16-byte key identifiers in key_ids, present only in version 1."
)]
#[wire_transient(
    data_size,
    doc = "Byte length of the system-specific data payload that follows."
)]
pub struct ProtectionSystemSpecificHeaderBox {
    /// FullBox version and flags. Version 0 omits key_ids, while version 1 includes kid_count and key_ids.
    pub full_header: FullBoxHeader,
    /// 16-byte UUID identifying the content protection system that interprets data.
    #[wire(hex)]
    pub system_id: [u8; 16],
    /// List of 16-byte content key identifiers (KIDs) referenced by this header, present only in version 1.
    pub key_ids: Vec<[u8; 16]>,
    /// Protection-system-specific payload bytes of length data_size.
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
#[wire(name = "frma", spec = media_standards::ISO_14496_12_2022, syntax = "8.12.3")]
pub struct OriginalFormatBox {
    /// FourCC of the original unprotected sample entry format replaced by the protected sample entry.
    #[wire(fourcc)]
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

/// `SchemeTypeBox` (`schm` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "schm", spec = media_standards::ISO_14496_12_2022, syntax = "8.12.6")]
pub struct SchemeTypeBox {
    /// FullBox version (must be 0) and flags. Bit 0 (0x000001) indicates that scheme_uri is present.
    pub full_header: FullBoxHeader,
    /// FourCC identifying the protection scheme (for example, cenc or cbcs).
    #[wire(fourcc)]
    pub scheme_type: FourCC,
    /// 32-bit scheme version number defined by scheme_type.
    pub scheme_version: u32,
    /// Optional NUL-terminated UTF-8 URI for obtaining scheme support, present when flags bit 0 (0x000001) is set.
    pub scheme_uri: Option<String>,
}

impl WireInspect for SchemeTypeBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version != 0 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::SCHM,
                version: full_header.version,
            });
        }
        let scheme_type = FourCC::from_be_u32(c.u32_be(f.scheme_type)?);
        let scheme_version = c.u32_be(f.scheme_version)?;
        let scheme_uri = if (full_header.flags & 0x0000_0001) != 0 && c.has_remaining() {
            let raw = c.remaining_bytes(f.scheme_uri);
            let trimmed = match raw.iter().position(|&b| b == 0) {
                Some(idx) => &raw[..idx],
                None => &raw[..],
            };
            let uri = String::from_utf8_lossy(trimmed).into_owned();
            c.annotate_field(f.scheme_uri, || {
                (SyntaxValue::Text(Cow::Owned(uri.clone())), None)
            });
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
            flags |= 0x0000_0001;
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
    doc = "First reserved byte before the pattern byte (written as 0)."
)]
#[wire_scope(
    pattern,
    doc = "1-byte bitfield holding reserved bits in version 0 or the 4-bit crypt and skip pattern counts in version 1."
)]
#[wire_transient(
    pattern_reserved,
    doc = "8-bit reserved pattern byte present in version 0 in place of crypt and skip block counts."
)]
#[wire_transient(
    constant_iv_size,
    doc = "Byte length of default_constant_iv, present only when default_is_protected is 1 and default_per_sample_iv_size is 0."
)]
pub struct TrackEncryptionBox {
    /// FullBox version and flags. Version 0 reserves the pattern byte, while version 1 enables 4-bit crypt and skip pattern fields.
    pub full_header: FullBoxHeader,
    /// Number of 16-byte blocks encrypted per pattern cycle, taken from the upper nibble in version 1 and zero in version 0.
    pub default_crypt_byte_block: u8,
    /// Number of 16-byte blocks left clear per pattern cycle, taken from the lower nibble in version 1 and zero in version 0.
    pub default_skip_byte_block: u8,
    /// Selects protected (1) or clear (0) samples by default. Protected samples with a per-sample IV size of zero use a constant IV.
    pub default_is_protected: u8,
    /// Default per-sample initialization vector length in bytes (typically 0, 8, or 16). 0 with default_is_protected == 1 selects default_constant_iv.
    pub default_per_sample_iv_size: u8,
    /// 16-byte default content key identifier (KID) applied to protected samples in this track.
    #[wire(hex)]
    pub default_kid: [u8; 16],
    /// Constant initialization vector of length constant_iv_size, present only when default_is_protected is 1 and default_per_sample_iv_size is 0.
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
#[wire(name = "schi", spec = media_standards::ISO_14496_12_2022, syntax = "8.12.7")]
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
    pub tenc: Option<TrackEncryptionBox>,
    /// Additional or unrecognized child boxes inside schi preserved as raw headers and payloads.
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
        if let Some(tenc) = &self.tenc {
            writer.write_slice(&encode_box(FourCC::TENC, tenc)?);
        }
        for raw in &self.children {
            writer.write_slice(&raw.encode_to_bytes()?);
        }
        Ok(())
    }
}

/// `ProtectionSchemeInfoBox` (`sinf`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sinf", spec = media_standards::ISO_14496_12_2022, syntax = "8.12.2")]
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
    pub frma: OriginalFormatBox,
    /// Optional SchemeTypeBox (schm) identifying the protection scheme type, version, and URI.
    pub schm: Option<SchemeTypeBox>,
    /// Optional SchemeInformationBox (schi) carrying scheme-specific child boxes such as tenc.
    pub schi: Option<SchemeInformationBox>,
    /// Additional or unrecognized child boxes inside sinf preserved as raw headers and payloads.
    pub children: Vec<RawBox>,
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
        Ok(Self {
            frma,
            schm,
            schi,
            children,
        })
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
        writer.write_slice(&encode_box(FourCC::FRMA, &self.frma)?);
        if let Some(schm) = &self.schm {
            writer.write_slice(&encode_box(FourCC::SCHM, schm)?);
        }
        if let Some(schi) = &self.schi {
            writer.write_slice(&encode_box(FourCC::SCHI, schi)?);
        }
        for raw in &self.children {
            writer.write_slice(&raw.encode_to_bytes()?);
        }
        Ok(())
    }
}

/// `SampleAuxiliaryInformationSizesBox` (`saiz` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "saiz", spec = media_standards::ISO_14496_12_2022, syntax = "8.7.8")]
pub struct SampleAuxiliaryInformationSizesBox {
    /// FullBox version (must be 0) and flags. Bit 0 (0x000001) indicates aux_info_type and aux_info_type_parameter are present.
    pub full_header: FullBoxHeader,
    /// Optional FourCC identifying the sample auxiliary information type, present when flags bit 0 (0x000001) is set.
    #[wire(fourcc)]
    pub aux_info_type: Option<FourCC>,
    /// Optional 32-bit qualifier for aux_info_type, present when flags bit 0 (0x000001) is set.
    pub aux_info_type_parameter: Option<u32>,
    /// Uniform auxiliary information size in bytes per sample, or 0 when per-sample sizes are listed in sample_info_sizes.
    pub default_sample_info_size: u8,
    /// Number of samples described by this box, and the entry count of sample_info_sizes when default_sample_info_size is 0.
    pub sample_count: u32,
    /// Per-sample auxiliary information sizes in bytes, indexed by sample order, present only when default_sample_info_size is 0.
    pub sample_info_sizes: Vec<u8>,
}

impl WireInspect for SampleAuxiliaryInformationSizesBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version != 0 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::SAIZ,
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
        let default_sample_info_size = c.u8(f.default_sample_info_size)?;
        let sample_count = c.u32_be(f.sample_count)?;
        let mut sample_info_sizes = Vec::new();
        if default_sample_info_size == 0 {
            let cnt = sample_count as usize;
            if c.remaining() < cnt {
                return Err(Mp4FormatError::BoxTruncated {
                    box_type: FourCC::SAIZ,
                    expected: cnt as u64,
                    actual: c.remaining() as u64,
                });
            }
            sample_info_sizes = c.table_entries(f.sample_info_sizes, cnt, |ec, idx| {
                Ok::<_, Mp4FormatError>(ec.u8_indexed(f.sample_info_sizes, idx)?)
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
        if self.full_header.version != 0 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::SAIZ,
                version: self.full_header.version,
            });
        }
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
        if self.default_sample_info_size == 0
            && self.sample_info_sizes.len() != self.sample_count as usize
        {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::SAIZ,
                field: "sample_info_sizes",
                reason: format!(
                    "expected {} sample_info_sizes entries when default_sample_info_size == 0, got {}",
                    self.sample_count,
                    self.sample_info_sizes.len()
                ),
            });
        }
        FullBoxHeader::new(0, flags).encode(writer)?;
        if let Some((aux_type, aux_param)) = aux_fields {
            writer.write_slice(aux_type.as_bytes());
            writer.write_u32_be(aux_param);
        }
        writer.write_u8(self.default_sample_info_size);
        writer.write_u32_be(self.sample_count);
        if self.default_sample_info_size == 0 {
            writer.write_slice(&self.sample_info_sizes);
        }
        Ok(())
    }
}

/// `SampleAuxiliaryInformationOffsetsBox` (`saio` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "saio", spec = media_standards::ISO_14496_12_2022, syntax = "8.7.9")]
#[wire_transient(
    entry_count,
    doc = "Number of offset entries in offsets (1 for contiguous auxiliary data, or one per chunk or track run)."
)]
pub struct SampleAuxiliaryInformationOffsetsBox {
    /// FullBox version and flags. Version 0 uses 32-bit offsets and version 1 uses 64-bit offsets, while bit 0 (0x000001) enables aux_info_type fields.
    pub full_header: FullBoxHeader,
    /// Optional FourCC identifying the sample auxiliary information type, present when flags bit 0 (0x000001) is set.
    #[wire(fourcc)]
    pub aux_info_type: Option<FourCC>,
    /// Optional 32-bit qualifier for aux_info_type, present when flags bit 0 (0x000001) is set.
    pub aux_info_type_parameter: Option<u32>,
    /// Byte offsets to sample auxiliary information blocks (32-bit in v0, 64-bit in v1), file-relative in moov or relative to the fragment base data offset in traf.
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
pub struct SampleEncryptionBox {
    /// FullBox version (must be 0) and flags. Bit 1 (0x000002) indicates per-sample subsample encryption tables follow each IV in payload.
    pub full_header: FullBoxHeader,
    /// Number of per-sample encryption entries packed sequentially inside payload.
    pub sample_count: u32,
    /// Unparsed per-sample IVs and optional subsample clear/protected byte-count tables, requiring the track's per-sample IV size (from tenc) to split.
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
        if !matches!(iv_size, 0 | 8 | 16) {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::SENC,
                field: "iv_size",
                reason: format!("invalid per_sample_iv_size {iv_size}, expected 0, 8, or 16"),
            });
        }
        let mut reader = ByteReader::from_bytes(self.payload.clone());
        let use_subsamples = self.uses_subsamples();
        let min_entry_bytes = usize::from(iv_size) + if use_subsamples { 2 } else { 0 };
        let count = self.sample_count as usize;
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
            if reader.remaining() < min_total {
                return Err(Mp4FormatError::BoxTruncated {
                    box_type: FourCC::SENC,
                    expected: min_total as u64,
                    actual: reader.remaining() as u64,
                });
            }
        }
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

impl WireEncode for SampleEncryptionBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.full_header.encode(writer)?;
        writer.write_u32_be(self.sample_count);
        writer.write_slice(&self.payload);
        Ok(())
    }
}
