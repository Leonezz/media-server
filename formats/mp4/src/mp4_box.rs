use bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireInspectWith, WireSchema,
};

use crate::{
    box_type::BoxType,
    boxes::{
        EventMessageBox, FileTypeBox, FreeSpaceBox, MediaDataBox, MetaBox, MovieBox,
        MovieFragmentBox, MovieFragmentRandomAccessBox, ProducerReferenceTimeBox,
        ProgressiveDownloadInfoBox, ProtectionSystemSpecificHeaderBox, SegmentIndexBox,
        SegmentTypeBox, SubsegmentIndexBox, UserDataBox,
        moov::{InventoryInput, MovieInventory},
    },
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::{BoxHeader, RawBox, encode_box, finish_exact_sub},
};

/// Top-level ISO BMFF / MP4 box AST enumerating all supported standard boxes plus [`RawBox`] fallback.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_14496_12_2022, syntax = "4.2")]
#[wire(name = "mp4_box", variant_scopes)]
#[wire_scope(
    box_header,
    doc = "Leading box header framing this top-level box and declaring its type and payload length."
)]
#[wire_scope(
    box_payload,
    doc = "Bounded payload bytes of this top-level box dispatched by box_type."
)]
#[wire_transient(
    unknown_payload,
    doc = "Unparsed payload bytes of an unrecognized top-level box type."
)]
pub enum Mp4Box {
    /// File type and brand compatibility declaration ('ftyp') payload.
    Ftyp(FileTypeBox),
    /// Segment type and brand compatibility declaration ('styp') payload for media segments.
    Styp(SegmentTypeBox),
    /// Progressive download bitrate and initial delay table ('pdin') payload.
    Pdin(ProgressiveDownloadInfoBox),
    /// Movie metadata container ('moov') payload holding the movie header and tracks.
    Moov(Box<MovieBox>),
    /// Movie fragment metadata container ('moof') payload.
    Moof(MovieFragmentBox),
    /// Media data container ('mdat') payload holding raw media samples.
    Mdat(MediaDataBox),
    /// Free-space padding ('free') payload whose contents may be ignored.
    Free(FreeSpaceBox),
    /// Skippable free-space padding ('skip') payload whose contents may be ignored.
    Skip(FreeSpaceBox),
    /// Segment index ('sidx') payload mapping subsegment byte ranges and durations.
    Sidx(SegmentIndexBox),
    /// Subsegment index mapping byte ranges to the levels defined by the level assignment box.
    Ssix(SubsegmentIndexBox),
    /// Producer reference time ('prft') payload associating NTP wall-clock time with media time.
    Prft(ProducerReferenceTimeBox),
    /// In-band event message ('emsg') payload carrying timed application events.
    Emsg(EventMessageBox),
    /// Movie fragment random access ('mfra') payload indexing fragment sync points.
    Mfra(MovieFragmentRandomAccessBox),
    /// Protection system specific header ('pssh') payload carrying DRM initialization data.
    Pssh(ProtectionSystemSpecificHeaderBox),
    /// Untimed descriptive metadata in a meta box, including the handler that identifies its format.
    Meta(MetaBox),
    /// User-defined metadata container ('udta') payload.
    Udta(UserDataBox),
    #[wire(skip)]
    Unknown(RawBox),
}

impl Mp4Box {
    /// Preflight the expansion of a bounded moov or moof without allocating
    /// rows. Stop at the first unknown sibling boundary at each level. The
    /// full reader still owns validation and reports any damaged children.
    pub fn declared_samples_in(kind: FourCC, mut payload: &[u8]) -> usize {
        use crate::boxes::{CompactSampleSizeBox, SampleSizeBox, TrackRunBox};
        let mut total = 0usize;
        while !payload.is_empty() {
            let Ok((header, body)) = BoxHeader::decode_prefix(payload) else {
                break;
            };
            let len = header.payload_size.unwrap_or(body.len() as u64);
            let Ok(len) = usize::try_from(len) else { break };
            let Some((child, suffix)) = body.split_at_checked(len) else {
                break;
            };
            payload = suffix;
            let mut cursor = ByteReader::from_slice(child);
            // The allowed edges form two fixed, acyclic paths. Neither
            // compressed data nor unknown containers are descended into.
            let count = match (kind, header.box_type) {
                (FourCC::MOOV, FourCC::TRAK)
                | (FourCC::TRAK, FourCC::MDIA)
                | (FourCC::MDIA, FourCC::MINF)
                | (FourCC::MINF, FourCC::STBL)
                | (FourCC::MOOF, FourCC::TRAF) => Self::declared_samples_in(header.box_type, child),
                (FourCC::TRAF, FourCC::TRUN) => {
                    TrackRunBox::read_prefix(&mut cursor).map_or(0, |(_, count)| count as usize)
                }
                (FourCC::STBL, FourCC::STSZ) => SampleSizeBox::read_prefix(&mut cursor)
                    .map_or(0, |(_, _, count)| count as usize),
                (FourCC::STBL, FourCC::STZ2) => CompactSampleSizeBox::read_prefix(&mut cursor)
                    .map_or(0, |(_, _, count)| count as usize),
                _ => 0,
            };
            total = total.saturating_add(count);
        }
        total
    }

    /// Whole-box counterpart used at capture admission. A damaged top-level
    /// length cannot establish any complete sample table.
    pub fn declared_samples(bytes: &[u8]) -> usize {
        let Ok((header, payload)) = BoxHeader::decode_prefix(bytes) else {
            return 0;
        };
        if header
            .payload_size
            .is_some_and(|n| n != payload.len() as u64)
        {
            return 0;
        }
        Self::declared_samples_in(header.box_type, payload)
    }

    /// Return the canonical [`BoxType`] for this box node.
    pub fn box_type(&self) -> BoxType {
        match self {
            Self::Ftyp(_) => BoxType::Ftyp,
            Self::Styp(_) => BoxType::Styp,
            Self::Pdin(_) => BoxType::Pdin,
            Self::Moov(_) => BoxType::Moov,
            Self::Moof(_) => BoxType::Moof,
            Self::Mdat(_) => BoxType::Mdat,
            Self::Free(_) => BoxType::Free,
            Self::Skip(_) => BoxType::Skip,
            Self::Sidx(_) => BoxType::Sidx,
            Self::Ssix(_) => BoxType::Ssix,
            Self::Prft(_) => BoxType::Prft,
            Self::Emsg(_) => BoxType::Emsg,
            Self::Mfra(_) => BoxType::Mfra,
            Self::Pssh(_) => BoxType::Pssh,
            Self::Meta(_) => BoxType::Meta,
            Self::Udta(_) => BoxType::Udta,
            Self::Unknown(raw) => BoxType::from_header(&raw.header),
        }
    }

    /// Parse a top-level [`Mp4Box`] from an already framed [`RawBox`].
    pub fn decode_from_raw(raw: &RawBox) -> Mp4FormatResult<Self> {
        Self::decode_payload(raw.header, &mut ByteReader::from_bytes(raw.payload.clone()))
    }

    fn decode_payload<C: ByteCursor>(header: BoxHeader, c: &mut C) -> Mp4FormatResult<Self> {
        let f = &Self::F;
        let parsed = match header.box_type {
            FourCC::FTYP => Self::Ftyp(c.scope(f.ftyp, FileTypeBox::decode_wire)?),
            FourCC::STYP => Self::Styp(c.scope(f.styp, SegmentTypeBox::decode_wire)?),
            FourCC::PDIN => Self::Pdin(c.scope(f.pdin, ProgressiveDownloadInfoBox::decode_wire)?),
            FourCC::MOOV => Self::Moov(Box::new(c.scope(f.moov, MovieBox::decode_wire)?)),
            FourCC::MOOF => Self::Moof(c.scope(f.moof, MovieFragmentBox::decode_wire)?),
            FourCC::MDAT => Self::Mdat(c.scope(f.mdat, MediaDataBox::decode_wire)?),
            FourCC::FREE => Self::Free(c.scope(f.free, FreeSpaceBox::decode_wire)?),
            FourCC::SKIP => {
                let mut space = c.scope(f.skip, FreeSpaceBox::decode_wire)?;
                space.box_type = FourCC::SKIP;
                Self::Skip(space)
            }
            FourCC::SIDX => Self::Sidx(c.scope(f.sidx, SegmentIndexBox::decode_wire)?),
            FourCC::SSIX => Self::Ssix(c.scope(f.ssix, SubsegmentIndexBox::decode_wire)?),
            FourCC::PRFT => Self::Prft(c.scope(f.prft, ProducerReferenceTimeBox::decode_wire)?),
            FourCC::EMSG => Self::Emsg(c.scope(f.emsg, EventMessageBox::decode_wire)?),
            FourCC::MFRA => Self::Mfra(c.scope(f.mfra, |c| {
                MovieFragmentRandomAccessBox::decode_payload(c, Some(header.header_size))
            })?),
            FourCC::PSSH => {
                Self::Pssh(c.scope(f.pssh, ProtectionSystemSpecificHeaderBox::decode_wire)?)
            }
            FourCC::META => Self::Meta(c.scope(f.meta, MetaBox::decode_wire)?),
            FourCC::UDTA => Self::Udta(c.scope(f.udta, UserDataBox::decode_wire)?),
            _ => Self::Unknown(RawBox {
                header,
                payload: c.remaining_bytes(f.unknown_payload),
            }),
        };
        finish_exact_sub(c)?;
        Ok(parsed)
    }

    /// Serialize this box including its complete outer ISO BMFF box header.
    pub fn encode_to_box_bytes(&self) -> Mp4FormatResult<Bytes> {
        match self {
            Self::Ftyp(b) => encode_box(FourCC::FTYP, b),
            Self::Styp(b) => encode_box(FourCC::STYP, b),
            Self::Pdin(b) => encode_box(FourCC::PDIN, b),
            Self::Moov(b) => encode_box(FourCC::MOOV, b.as_ref()),
            Self::Moof(b) => encode_box(FourCC::MOOF, b),
            Self::Mdat(b) => encode_box(FourCC::MDAT, b),
            Self::Free(b) => encode_box(FourCC::FREE, b),
            Self::Skip(b) => encode_box(FourCC::SKIP, b),
            Self::Sidx(b) => encode_box(FourCC::SIDX, b),
            Self::Ssix(b) => encode_box(FourCC::SSIX, b),
            Self::Prft(b) => encode_box(FourCC::PRFT, b),
            Self::Emsg(b) => encode_box(FourCC::EMSG, b),
            Self::Mfra(b) => encode_box(FourCC::MFRA, b),
            Self::Pssh(b) => encode_box(FourCC::PSSH, b),
            Self::Meta(b) => encode_box(FourCC::META, b),
            Self::Udta(b) => encode_box(FourCC::UDTA, b),
            Self::Unknown(raw) => raw.encode_to_bytes(),
        }
    }
}

impl WireInspect for Mp4Box {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        Self::read_box(c, None)
    }
}

impl WireInspectWith<InventoryInput> for Mp4Box {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, input: InventoryInput) -> Mp4FormatResult<Self> {
        Self::read_box(c, Some(input.0))
    }
}

impl Mp4Box {
    /// Use the same bounded recovery as MovieInventory for an inspection
    /// that needs the unaffected siblings of a malformed track or entry.
    pub fn inspect_inventory(bytes: Bytes) -> wire_codec::InspectReport<Self, Mp4FormatError> {
        Self::inspect_bytes_with(bytes.clone(), InventoryInput(bytes))
    }

    fn read_box<C: ByteCursor>(c: &mut C, input: Option<Bytes>) -> Mp4FormatResult<Self> {
        let f = &Self::F;
        let header = c.scope(f.box_header, BoxHeader::decode_wire)?;
        let payload_len = match header.payload_size {
            Some(sz) => usize::try_from(sz)
                .map_err(|_| Mp4FormatError::SizeOverflow("top-level box payload"))?,
            None => c.remaining(),
        };
        if c.remaining() < payload_len {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: header.box_type,
                expected: payload_len as u64,
                actual: c.remaining() as u64,
            });
        }
        c.sub_bytes(f.box_payload, payload_len, |sub| {
            if header.box_type == FourCC::MOOV
                && let Some(input) = input
            {
                let start = header.header_size as usize;
                let payload = input.slice(start..start + payload_len);
                let inventory = sub.scope(f.moov, |cursor| {
                    MovieInventory::decode_wire_with(cursor, InventoryInput(payload))
                })?;
                finish_exact_sub(sub)?;
                return Ok(Self::Moov(Box::new(inventory.movie)));
            }
            Self::decode_payload(header, sub)
        })
    }
}

impl WireDecode for Mp4Box {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for Mp4Box {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let bytes = self.encode_to_box_bytes()?;
        writer.write_slice(&bytes);
        Ok(())
    }
}
