use std::borrow::Cow;

use bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, SyntaxValue, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::{
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::{BoxHeader, FullBoxHeader, RawBox, encode_box, finish_exact_sub},
};

const SELF_CONTAINED_FLAG: u32 = 0x0000_0001;

fn decode_c_string(bytes: &[u8]) -> String {
    let trimmed = match bytes.iter().position(|&b| b == 0) {
        Some(idx) => &bytes[..idx],
        None => bytes,
    };
    String::from_utf8_lossy(trimmed).into_owned()
}

/// `DataEntryUrlBox` (`url ` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "url ", spec = media_standards::ISO_14496_12_2022, syntax = "8.7.2")]
pub struct DataEntryUrlBox {
    /// FullBox header (version 0). Flag bit 0x000001 indicates media data is in the same file.
    pub full_header: FullBoxHeader,
    /// NUL-terminated UTF-8 URL of external media data, omitted when self-contained flag 0x000001 is set and payload is empty.
    pub location: String,
}

impl DataEntryUrlBox {
    pub fn self_contained() -> Self {
        Self {
            full_header: FullBoxHeader::new(0, SELF_CONTAINED_FLAG),
            location: String::new(),
        }
    }

    pub fn is_self_contained(&self) -> bool {
        self.full_header.flags & SELF_CONTAINED_FLAG != 0
    }
}

impl WireInspect for DataEntryUrlBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version != 0 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::URL_,
                version: full_header.version,
            });
        }
        let raw = c.remaining_bytes(f.location);
        let location = if full_header.flags & SELF_CONTAINED_FLAG != 0 && raw.is_empty() {
            String::new()
        } else {
            decode_c_string(&raw)
        };
        c.annotate_field(f.location, || {
            (SyntaxValue::Text(Cow::Owned(location.clone())), None)
        });
        Ok(Self {
            full_header,
            location,
        })
    }
}

impl WireDecode for DataEntryUrlBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for DataEntryUrlBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if self.full_header.version != 0 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::URL_,
                version: self.full_header.version,
            });
        }
        if self.location.contains('\0') {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::URL_,
                field: "location",
                reason: "url location must not contain embedded NUL".to_owned(),
            });
        }
        self.full_header.encode(writer)?;
        if !self.is_self_contained() || !self.location.is_empty() {
            writer.write_slice(self.location.as_bytes());
            writer.write_u8(0);
        }
        Ok(())
    }
}

/// `DataEntryUrnBox` (`urn ` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "urn ", spec = media_standards::ISO_14496_12_2022, syntax = "8.7.2")]
pub struct DataEntryUrnBox {
    /// FullBox header (version 0). Flag bit 0x000001 indicates media data is in the same file.
    pub full_header: FullBoxHeader,
    /// NUL-terminated UTF-8 URN name identifying external media data, omitted when the payload is empty (self-contained).
    pub name: String,
    /// Optional NUL-terminated UTF-8 location URL following the NUL-terminated name.
    pub location: String,
}

impl WireInspect for DataEntryUrnBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version != 0 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::URN_,
                version: full_header.version,
            });
        }
        let rem = c.remaining();
        let (name, location) = if rem == 0 {
            (String::new(), String::new())
        } else {
            let mut peek_buf = vec![0u8; rem];
            let peeked = c.peek_up_to(&mut peek_buf);
            if let Some(nul) = peek_buf[..peeked].iter().position(|&b| b == 0) {
                let name_bytes = c.bytes(f.name, nul + 1)?;
                let n = decode_c_string(&name_bytes[..nul]);
                c.annotate_field(f.name, || (SyntaxValue::Text(Cow::Owned(n.clone())), None));
                let loc_bytes = c.remaining_bytes(f.location);
                let l = decode_c_string(&loc_bytes);
                c.annotate_field(f.location, || {
                    (SyntaxValue::Text(Cow::Owned(l.clone())), None)
                });
                (n, l)
            } else {
                let name_bytes = c.remaining_bytes(f.name);
                let n = String::from_utf8_lossy(&name_bytes).into_owned();
                c.annotate_field(f.name, || (SyntaxValue::Text(Cow::Owned(n.clone())), None));
                (n, String::new())
            }
        };
        Ok(Self {
            full_header,
            name,
            location,
        })
    }
}

impl WireDecode for DataEntryUrnBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for DataEntryUrnBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if self.full_header.version != 0 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::URN_,
                version: self.full_header.version,
            });
        }
        if self.name.contains('\0') {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::URN_,
                field: "name",
                reason: "urn name must not contain embedded NUL".to_owned(),
            });
        }
        if self.location.contains('\0') {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::URN_,
                field: "location",
                reason: "urn location must not contain embedded NUL".to_owned(),
            });
        }
        self.full_header.encode(writer)?;
        if (self.full_header.flags & SELF_CONTAINED_FLAG) == 0
            || !self.name.is_empty()
            || !self.location.is_empty()
        {
            writer.write_slice(self.name.as_bytes());
            writer.write_u8(0);
            writer.write_slice(self.location.as_bytes());
            writer.write_u8(0);
        }
        Ok(())
    }
}

/// QuickTime media data reference of type alis. The alias record belongs
/// to the platform file system and is never resolved while parsing media.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::QTFF)]
#[wire(name = "alis")]
pub struct DataEntryAliasBox {
    /// Version and flags of the alias data reference, with bit zero set for media in the same file.
    pub full_header: FullBoxHeader,
    /// Macintosh alias record identifying the file containing the referenced media data.
    pub record: Bytes,
}

impl WireInspect for DataEntryAliasBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = Self::F;
        Ok(Self {
            full_header: c.scope(f.full_header, FullBoxHeader::decode_wire)?,
            record: c.remaining_bytes(f.record),
        })
    }
}

impl WireDecode for DataEntryAliasBox {
    type Error = Mp4FormatError;
    fn decode<B: Buf + Clone>(r: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(r)
    }
}

impl WireEncode for DataEntryAliasBox {
    type Error = Mp4FormatError;
    fn encode(&self, w: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.full_header.encode(w)?;
        w.write_slice(&self.record);
        Ok(())
    }
}

/// Entry inside `DataReferenceBox` (`dref`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataReferenceEntry {
    Alias(DataEntryAliasBox),
    Url(DataEntryUrlBox),
    Urn(DataEntryUrnBox),
    Unknown(RawBox),
}

impl DataReferenceEntry {
    /// Only the empty version-zero QuickTime self reference has an
    /// unambiguous local interpretation without resolving alias data.
    pub fn is_self_contained(&self) -> bool {
        match self {
            Self::Url(url) => url.is_self_contained(),
            Self::Alias(alias) => {
                alias.full_header == FullBoxHeader::new(0, SELF_CONTAINED_FLAG)
                    && alias.record.is_empty()
            }
            Self::Urn(_) | Self::Unknown(_) => false,
        }
    }

    pub fn encode_box_bytes(&self) -> Mp4FormatResult<Bytes> {
        match self {
            Self::Alias(alias) => encode_box(FourCC::ALIS, alias),
            Self::Url(u) => encode_box(FourCC::URL_, u),
            Self::Urn(u) => encode_box(FourCC::URN_, u),
            Self::Unknown(raw) => raw.encode_to_bytes(),
        }
    }
}

/// `DataReferenceBox` (`dref` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "dref", spec = media_standards::ISO_14496_12_2022, syntax = "8.7.2")]
#[wire_transient(
    entry_count,
    doc = "32-bit count of data reference child boxes following this field."
)]
#[wire_scope(box_header, doc = "Header of the current data reference child box.")]
#[wire_scope(
    box_payload,
    doc = "Bounded payload bytes of the current data reference child box."
)]
#[wire_scope(alias, direct_only, spec = media_standards::QTFF, doc = "QuickTime alias data reference selecting the file that contains the media.")]
#[wire_scope(url, doc = "Parsed 'url ' data entry payload when box_type is 'url '.")]
#[wire_scope(urn, doc = "Parsed 'urn ' data entry payload when box_type is 'urn '.")]
#[wire_transient(
    unknown_payload,
    doc = "Unparsed payload bytes of an unrecognized data reference entry box."
)]
pub struct DataReferenceBox {
    /// Version and flags introducing the data reference table. The version is 0.
    pub full_header: FullBoxHeader,
    /// Indexed data reference entries (0..entry_count) referenced by 1-based sample entry data_reference_index.
    pub entries: Vec<DataReferenceEntry>,
}

impl DataReferenceBox {
    pub fn self_contained() -> Self {
        Self {
            full_header: FullBoxHeader::new(0, 0),
            entries: vec![DataReferenceEntry::Url(DataEntryUrlBox::self_contained())],
        }
    }
}

impl WireInspect for DataReferenceBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::DREF))?;
        let entry_count = c.u32_be(f.entry_count)? as usize;
        let min_bytes = entry_count
            .checked_mul(8)
            .ok_or(Mp4FormatError::SizeOverflow("dref entries"))?;
        if c.remaining() < min_bytes {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::DREF,
                expected: min_bytes as u64,
                actual: c.remaining() as u64,
            });
        }

        let mut entries = Vec::with_capacity(entry_count);
        for idx in 0..entry_count {
            let entry = c.scope_indexed(f.entries, idx as u32, |bc| {
                let header = bc.scope(f.box_header, BoxHeader::decode_wire)?;
                let payload_len = match header.payload_size {
                    Some(sz) => usize::try_from(sz)
                        .map_err(|_| Mp4FormatError::SizeOverflow("dref child box"))?,
                    None => bc.remaining(),
                };
                if bc.remaining() < payload_len {
                    return Err(Mp4FormatError::BoxTruncated {
                        box_type: header.box_type,
                        expected: payload_len as u64,
                        actual: bc.remaining() as u64,
                    });
                }
                bc.sub_bytes(f.box_payload, payload_len, |sub| {
                    if header.box_type == FourCC::ALIS {
                        let alias = sub.scope(f.alias, DataEntryAliasBox::decode_wire)?;
                        finish_exact_sub(sub)?;
                        Ok(DataReferenceEntry::Alias(alias))
                    } else if header.box_type == FourCC::URL_ {
                        let url = sub.scope(f.url, DataEntryUrlBox::decode_wire)?;
                        finish_exact_sub(sub)?;
                        Ok(DataReferenceEntry::Url(url))
                    } else if header.box_type == FourCC::URN_ {
                        let urn = sub.scope(f.urn, DataEntryUrnBox::decode_wire)?;
                        finish_exact_sub(sub)?;
                        Ok(DataReferenceEntry::Urn(urn))
                    } else {
                        let payload = sub.remaining_bytes(f.unknown_payload);
                        Ok(DataReferenceEntry::Unknown(RawBox { header, payload }))
                    }
                })
            })?;
            entries.push(entry);
        }

        Ok(Self {
            full_header,
            entries,
        })
    }
}

impl WireDecode for DataReferenceBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for DataReferenceBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let count = u32::try_from(self.entries.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("dref entry count"))?;
        self.full_header.encode_v0(writer, FourCC::DREF)?;
        writer.write_u32_be(count);
        for entry in &self.entries {
            writer.write_slice(&entry.encode_box_bytes()?);
        }
        Ok(())
    }
}

/// `DataInformationBox` (`dinf`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "dinf", spec = media_standards::ISO_14496_12_2022, syntax = "8.7.1")]
#[wire_scope(
    child_box,
    doc = "Indexed child box entry within the data information container."
)]
#[wire_scope(box_header, doc = "Header of the current child box within dinf.")]
#[wire_scope(
    box_payload,
    doc = "Bounded payload bytes of the current child box within dinf."
)]
#[wire_transient(
    unknown_box,
    doc = "Skipped payload bytes of an unrecognized or duplicate child box within dinf."
)]
pub struct DataInformationBox {
    /// Required 'dref' child box declaring the locations of media data for the track.
    pub dref: DataReferenceBox,
}

impl DataInformationBox {
    pub fn self_contained() -> Self {
        Self {
            dref: DataReferenceBox::self_contained(),
        }
    }
}

impl WireInspect for DataInformationBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut dref = None;
        crate::header::decode_child_boxes(
            c,
            f.child_box,
            f.box_header,
            f.box_payload,
            |hdr, sub| {
                if hdr.box_type == FourCC::DREF && dref.is_none() {
                    let parsed = sub.scope(f.dref, DataReferenceBox::decode_wire)?;
                    finish_exact_sub(sub)?;
                    dref = Some(parsed);
                } else {
                    sub.advance(f.unknown_box, sub.remaining())?;
                }
                Ok(())
            },
        )?;
        let dref = dref.ok_or(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::DINF,
            child: FourCC::DREF,
        })?;
        Ok(Self { dref })
    }
}

impl WireDecode for DataInformationBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for DataInformationBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_slice(&encode_box(FourCC::DREF, &self.dref)?);
        Ok(())
    }
}
