use bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireSchema,
};

use super::streaming::read_nul_utf8;
use crate::{
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::{BoxHeader, FullBoxHeader, RawBox, encode_box, finish_exact_sub},
};

const SELF_CONTAINED_FLAG: u32 = 0x0000_0001;

fn check_data_entry(box_type: FourCC, flags: u32, has_location: bool) -> Mp4FormatResult<()> {
    if flags & SELF_CONTAINED_FLAG != 0 && (box_type != FourCC::URL_ || has_location) {
        return Err(Mp4FormatError::InvalidField {
            box_type,
            field: "flags",
            reason: "a self-contained data reference must be a URL entry without a location"
                .to_owned(),
        });
    }
    Ok(())
}

fn read_data_entry_header<C: ByteCursor>(
    c: &mut C,
    box_type: FourCC,
) -> Mp4FormatResult<FullBoxHeader> {
    let header = FullBoxHeader::decode_v0(c, box_type)?;
    check_data_entry(box_type, header.flags, c.has_remaining())
        .map_err(|e| c.field_error(FullBoxHeader::F.flags, e))?;
    Ok(header)
}

/// `DataEntryUrlBox` (`url ` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "url ", spec = media_standards::ISO_14496_12_2026, syntax = "8.7.2.2")]
pub struct DataEntryUrlBox {
    /// FullBox header (version 0). Flag bit 0x000001 indicates media data is in the same file.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// NUL-terminated UTF-8 URL of external media data, omitted when the self-contained flag is set.
    #[wire(domain = Text)]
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
        let full_header = c.scope(f.full_header, |c| read_data_entry_header(c, FourCC::URL_))?;
        let location = if full_header.flags & SELF_CONTAINED_FLAG != 0 {
            String::new()
        } else {
            read_nul_utf8(c, f.location, FourCC::URL_, "location")?
        };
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
        check_data_entry(
            FourCC::URL_,
            self.full_header.flags,
            !self.location.is_empty(),
        )?;
        if self.location.contains('\0') {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::URL_,
                field: "location",
                reason: "url location must not contain embedded NUL".to_owned(),
            });
        }
        self.full_header.encode_v0(writer, FourCC::URL_)?;
        if !self.is_self_contained() {
            writer.write_slice(self.location.as_bytes());
            writer.write_u8(0);
        }
        Ok(())
    }
}

/// `DataEntryUrnBox` (`urn ` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "urn ", spec = media_standards::ISO_14496_12_2026, syntax = "8.7.2.2")]
pub struct DataEntryUrnBox {
    /// Version 0 header. Self-contained references use a URL entry instead.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Required NUL-terminated UTF-8 URN name identifying external media data.
    #[wire(domain = Text)]
    pub name: String,
    /// Optional NUL-terminated UTF-8 location URL following the NUL-terminated name.
    #[wire(domain = Text)]
    pub location: String,
}

impl WireInspect for DataEntryUrnBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| read_data_entry_header(c, FourCC::URN_))?;
        let name = read_nul_utf8(c, f.name, FourCC::URN_, "name")?;
        let location = if c.has_remaining() {
            read_nul_utf8(c, f.location, FourCC::URN_, "location")?
        } else {
            String::new()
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
        check_data_entry(
            FourCC::URN_,
            self.full_header.flags,
            !self.location.is_empty(),
        )?;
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
        self.full_header.encode_v0(writer, FourCC::URN_)?;
        writer.write_slice(self.name.as_bytes());
        writer.write_u8(0);
        if !self.location.is_empty() {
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
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Macintosh alias record identifying the file containing the referenced media data.
    #[wire(domain = Opaque)]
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
#[wire(name = "dref", spec = media_standards::ISO_14496_12_2026, syntax = "8.7.2.2")]
#[wire_transient(
    entry_count,
    domain = Numeric,
    doc = "32-bit count of data reference child boxes following this field."
)]
#[wire_scope(box_header, doc = "Header of the current data reference child box.")]
#[wire_transient(
    box_type,
    fourcc,
    values = crate::box_type::DataEntryBoxType,
    syntax = "4.2.2",
    doc = "Child FourCC selecting a data reference entry, free space, or an extended UUID header."
)]
#[wire_scope(
    box_payload,
    doc = "Bounded payload bytes of the current data reference child box."
)]
#[wire_scope(alias, direct_only, spec = media_standards::QTFF, doc = "QuickTime alias data reference selecting the file that contains the media.")]
#[wire_scope(url, doc = "Parsed 'url ' data entry payload when box_type is 'url '.")]
#[wire_scope(urn, doc = "Parsed 'urn ' data entry payload when box_type is 'urn '.")]
#[wire_transient(
    unknown_payload,
    domain = Opaque,
    doc = "Unparsed payload bytes of an unrecognized data reference entry box."
)]
pub struct DataReferenceBox {
    /// Version and flags introducing the data reference table. The version is 0.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Indexed data reference entries (0..entry_count) referenced by 1-based sample entry data_reference_index.
    #[wire(domain = Structure)]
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

fn require_data_references(count: u32) -> Mp4FormatResult<u32> {
    if count == 0 {
        return Err(Mp4FormatError::InvalidField {
            box_type: FourCC::DREF,
            field: "entry_count",
            reason: "a data reference box requires at least one entry".to_owned(),
        });
    }
    Ok(count)
}

impl WireInspect for DataReferenceBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::DREF))?;
        let entry_count = c.try_map_u32_be(f.entry_count, require_data_references)? as usize;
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
                let header = bc.scope(f.box_header, |hc| {
                    BoxHeader::decode_child_with_type(hc, f.box_type)
                })?;
                let payload_len = header.child_payload_len()?;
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
        require_data_references(count)?;
        writer.transaction(|w| {
            self.full_header.encode_v0(w, FourCC::DREF)?;
            w.write_u32_be(count);
            for entry in &self.entries {
                w.write_slice(&entry.encode_box_bytes()?);
            }
            Ok(())
        })
    }
}

/// `DataInformationBox` (`dinf`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "dinf", spec = media_standards::ISO_14496_12_2026, syntax = "8.7.1.2")]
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
    domain = Opaque,
    doc = "Skipped payload bytes of an unrecognized or duplicate child box within dinf."
)]
pub struct DataInformationBox {
    /// Required 'dref' child box declaring the locations of media data for the track.
    #[wire(domain = Structure)]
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

#[cfg(test)]
mod tests {
    use bytes::BytesMut;
    use wire_codec::{BitHit, BitSpan, NodeStatus, SyntaxValue};

    use super::*;

    #[test]
    fn data_references_need_a_count_and_bounded_children() {
        let empty = [0u8; 8];
        let report = DataReferenceBox::inspect_slice(&empty);
        let no_entries = DataReferenceBox {
            full_header: FullBoxHeader::default(),
            entries: Vec::new(),
        };
        for error in [
            report.parsed.unwrap_err(),
            DataReferenceBox::decode_exact(&empty[..]).unwrap_err(),
            no_entries.encode_to_bytes().unwrap_err(),
        ] {
            assert!(matches!(
                error,
                Mp4FormatError::InvalidField {
                    box_type: FourCC::DREF,
                    field: "entry_count",
                    ..
                }
            ));
        }
        let count = report.tree.find_by_path("entry_count").unwrap();
        assert_eq!(count.status, NodeStatus::Invalid);
        assert_eq!(count.span.byte_range(), 4..8);
        let open = b"\0\0\0\0\0\0\0\x01\0\0\0\0url \0\0\0\x01";
        let report = DataReferenceBox::inspect_slice(open);
        for error in [
            report.parsed.unwrap_err(),
            DataReferenceBox::decode_exact(&open[..]).unwrap_err(),
        ] {
            assert!(matches!(error, Mp4FormatError::OpenEndedChild));
        }
        let size = report
            .tree
            .find_by_path("entries[0].box_header.size")
            .unwrap();
        assert_eq!(size.status, NodeStatus::Invalid);
        assert_eq!(size.span.byte_range(), 8..12);
        assert_eq!(
            report.tree.node_at_bit(size.span.start),
            BitHit::Node(size.id)
        );
    }

    #[test]
    fn a_self_contained_reference_has_no_url_string_and_cannot_be_a_urn() {
        fn check_flags<T>(raw: &'static [u8], expected: FourCC)
        where
            T: WireInspect<Error = Mp4FormatError> + WireDecode<Error = Mp4FormatError>,
        {
            let mut plain = ByteReader::from_slice(raw);
            let (report, suffix) = T::inspect_prefix(Bytes::from_static(raw));
            for result in [
                report.parsed,
                T::decode(&mut plain),
                T::decode_exact(raw),
                T::inspect_slice(raw).parsed,
            ] {
                assert!(matches!(
                    result,
                    Err(Mp4FormatError::InvalidField { box_type, field: "flags", .. })
                        if box_type == expected
                ));
            }
            assert_eq!(suffix.as_ref(), &raw[4..]);
            assert_eq!(plain.read_remaining_bytes(), suffix);
            let tree = report.tree;
            let version = tree.find_by_path("full_header.version").unwrap();
            assert_eq!(version.status, NodeStatus::Ok);
            assert_eq!(version.span.byte_range(), 0..1);
            let flags = tree.find_by_path("full_header.flags").unwrap();
            assert_eq!(flags.status, NodeStatus::Invalid);
            assert_eq!(flags.value, SyntaxValue::UInt(1));
            assert_eq!(flags.span, BitSpan::from_byte_range(1, 4));
            assert_eq!(tree.node_at_bit(flags.span.start), BitHit::Node(flags.id));
            assert_eq!(tree.diagnostics.len(), 1);
            assert_eq!(tree.diagnostics[0].node_id, flags.id);
            assert_eq!(tree.diagnostics[0].span, flags.span);
        }

        check_flags::<DataEntryUrlBox>(b"\0\0\0\x01\0", FourCC::URL_);
        check_flags::<DataEntryUrnBox>(b"\0\0\0\x01urn:test\0", FourCC::URN_);
        let mut dref = DataReferenceBox::self_contained();
        dref.entries.push(DataReferenceEntry::Url(DataEntryUrlBox {
            full_header: FullBoxHeader::new(0, 1),
            location: "file".to_owned(),
        }));
        let mut bytes = BytesMut::from(&b"prefix"[..]);
        for error in [
            DataEntryUrnBox {
                full_header: FullBoxHeader::new(0, 1),
                name: "urn:test".to_owned(),
                location: String::new(),
            }
            .encode_to_bytes()
            .unwrap_err(),
            dref.encode(&mut ByteWriter::new(&mut bytes)).unwrap_err(),
        ] {
            assert!(matches!(
                error,
                Mp4FormatError::InvalidField { field: "flags", .. }
            ));
        }
        assert_eq!(bytes.as_ref(), b"prefix");
    }

    #[test]
    fn data_entry_strings_are_terminated_and_a_urn_location_is_optional() {
        let raw = b"\0\0\0\0urn:test\0";
        let report = DataEntryUrnBox::inspect_slice(raw);
        let urn = DataEntryUrnBox::decode_exact(&raw[..]).unwrap();
        assert_eq!(report.parsed.unwrap(), urn);
        assert_eq!(urn.encode_to_bytes().unwrap().as_ref(), raw);
        assert_eq!(
            report.tree.find_by_path("name").unwrap().span.byte_range(),
            4..13
        );
        assert!(report.tree.find_by_path("location").is_none());
        let bad = b"\0\0\0\0file";
        assert!(matches!(
            DataEntryUrlBox::decode_exact(&bad[..]),
            Err(Mp4FormatError::InvalidField {
                field: "location",
                ..
            })
        ));
        assert!(matches!(
            DataEntryUrnBox::inspect_slice(bad).parsed,
            Err(Mp4FormatError::InvalidField { field: "name", .. })
        ));
        let bad = DataEntryUrlBox::inspect_slice(b"\0\0\0\0\xff\0");
        assert!(matches!(
            bad.parsed,
            Err(Mp4FormatError::InvalidUtf8 {
                field: "location",
                ..
            })
        ));
        assert_eq!(
            bad.tree.find_by_path("location").unwrap().status,
            NodeStatus::Invalid
        );
    }
}
