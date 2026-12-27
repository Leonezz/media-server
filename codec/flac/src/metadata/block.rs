//! RFC 9639 §§8.1–8.6. Block payloads are separate from the metadata
//! sequence so the first STREAMINFO cannot be dropped or reordered.
use crate::{CueSheet, FlacError, Picture, VorbisComment};
use bytes::Bytes;
use std::fmt;
use wire_codec::{ByteCursor, ByteWriter, InspectLabel, WireEncode, WireSchema};

/// A 7-bit code reserved for future FLAC extensions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ReservedBlockType(u8);
impl From<ReservedBlockType> for u64 {
    fn from(value: ReservedBlockType) -> Self {
        u64::from(value.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table="flac.metadata_type",spec=media_standards::RFC9639, clause="Table 2")]
pub enum BlockType {
    #[inspect(value = 0, label = "Stream information")]
    StreamInfo,
    #[inspect(value = 1)]
    Padding,
    #[inspect(value = 2)]
    Application,
    #[inspect(value = 3, label = "Seek table")]
    SeekTable,
    #[inspect(value = 4, label = "Vorbis comment")]
    VorbisComment,
    #[inspect(value = 5, label = "Cue sheet")]
    CueSheet,
    #[inspect(value = 6)]
    Picture,
    #[inspect(range=7..=126,status=reserved)]
    Reserved(ReservedBlockType),
}
impl TryFrom<u8> for BlockType {
    type Error = FlacError;
    fn try_from(code: u8) -> Result<Self, FlacError> {
        Ok(match code {
            0 => Self::StreamInfo,
            1 => Self::Padding,
            2 => Self::Application,
            3 => Self::SeekTable,
            4 => Self::VorbisComment,
            5 => Self::CueSheet,
            6 => Self::Picture,
            7..=126 => Self::Reserved(ReservedBlockType(code)),
            _ => return Err(FlacError::MetadataType(code)),
        })
    }
}
impl From<BlockType> for u8 {
    fn from(kind: BlockType) -> Self {
        match kind {
            BlockType::StreamInfo => 0,
            BlockType::Padding => 1,
            BlockType::Application => 2,
            BlockType::SeekTable => 3,
            BlockType::VorbisComment => 4,
            BlockType::CueSheet => 5,
            BlockType::Picture => 6,
            BlockType::Reserved(code) => code.0,
        }
    }
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name="application",spec=media_standards::RFC9639,syntax="8.4",doc="Application-specific extension.")]
pub struct Application {
    /// Registered application identifier in wire order.
    id: [u8; 4],
    /// Payload defined by the registered application.
    data: Bytes,
}
impl Application {
    pub(super) const ID_LEN: usize = size_of::<[u8; 4]>();
    pub const fn id(&self) -> [u8; 4] {
        self.id
    }
    pub fn data(&self) -> &Bytes {
        &self.data
    }
    pub(super) fn read(c: &mut impl ByteCursor) -> Result<Self, FlacError> {
        let id = c.array(Self::F.id)?;
        let data = c.remaining_bytes(Self::F.data);
        Ok(Self { id, data })
    }
}
impl fmt::Debug for Application {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Application")
            .field("bytes", &self.data.len())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name="seek_point",spec=media_standards::RFC9639,syntax="8.5.1",doc="Native seek point or placeholder.")]
pub struct SeekPoint {
    /// First sample in the frame. All ones denotes a placeholder.
    sample_number: Option<u64>,
    #[wire(
        unit = "bytes",
        doc = "Offset relative to the first frame of the unmuxed stream."
    )]
    offset: u64,
    #[wire(unit = "samples", doc = "Per-channel samples in the target frame.")]
    frame_samples: u16,
}
impl SeekPoint {
    pub(super) const LEN: usize = 18;
    const PLACEHOLDER: u64 = u64::MAX;
    pub const fn sample_number(&self) -> Option<u64> {
        self.sample_number
    }
    /// Undefined for placeholders, retained only for byte-exact round trips.
    pub const fn raw_offset(&self) -> u64 {
        self.offset
    }
    /// Undefined for placeholders, retained only for byte-exact round trips.
    pub const fn raw_frame_samples(&self) -> u16 {
        self.frame_samples
    }
    pub(super) fn table(c: &mut impl ByteCursor) -> Result<Vec<Self>, FlacError> {
        let count = c.remaining() / Self::LEN;
        let row = Self::SCHEMA.root;
        c.table_entries_with_previous(row, count, |c, i, previous: Option<&Self>| {
            c.scope_indexed(row, i, |c| {
                let f = Self::F;
                let sample = c.u64_be(f.sample_number)?;
                let sample_number = (sample != Self::PLACEHOLDER).then_some(sample);
                if let (Some(prev), Some(current)) = (previous, sample_number)
                    && prev.sample_number.is_none_or(|n| n >= current)
                {
                    return Err(c.field_error(
                        f.sample_number,
                        FlacError::SeekOrder {
                            index: i,
                            sample: current,
                        },
                    ));
                }
                Ok(Self {
                    sample_number,
                    offset: c.u64_be(f.offset)?,
                    frame_samples: c.u16_be(f.frame_samples)?,
                })
            })
        })
    }
    fn write(&self, w: &mut ByteWriter<'_>) {
        w.write_u64_be(self.sample_number.unwrap_or(Self::PLACEHOLDER));
        w.write_u64_be(self.offset);
        w.write_u16_be(self.frame_samples);
    }
}

/// A reserved block carries a checked type code and an opaque byte range.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::RFC9639,syntax="8.1",doc="Reserved metadata block.")]
pub struct ReservedBlock {
    /// Reserved selector read in the common metadata block header.
    kind: ReservedBlockType,
    /// Payload whose syntax is not defined in this edition.
    data: Bytes,
}
impl ReservedBlock {
    pub(super) fn read(c: &mut impl ByteCursor, kind: ReservedBlockType) -> Self {
        Self {
            kind,
            data: c.remaining_bytes(Self::F.data),
        }
    }
    pub const fn kind(&self) -> ReservedBlockType {
        self.kind
    }
    pub fn data(&self) -> &Bytes {
        &self.data
    }
}
impl fmt::Debug for ReservedBlock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReservedBlock")
            .field("kind", &self.kind)
            .field("bytes", &self.data.len())
            .finish()
    }
}

/// Additional blocks retain their original order. Padding has only a
/// length. Reserved blocks and application payloads keep their exact bytes.
#[derive(Clone, PartialEq, Eq)]
pub enum MetadataBlock {
    Padding(usize),
    Application(Application),
    SeekTable(Vec<SeekPoint>),
    VorbisComment(VorbisComment),
    CueSheet(CueSheet),
    Picture(Picture),
    Reserved(ReservedBlock),
}
impl fmt::Debug for MetadataBlock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MetadataBlock")
            .field("kind", &self.kind())
            .finish_non_exhaustive()
    }
}
impl MetadataBlock {
    pub const fn kind(&self) -> BlockType {
        match self {
            Self::Padding(_) => BlockType::Padding,
            Self::Application(_) => BlockType::Application,
            Self::SeekTable(_) => BlockType::SeekTable,
            Self::VorbisComment(_) => BlockType::VorbisComment,
            Self::CueSheet(_) => BlockType::CueSheet,
            Self::Picture(_) => BlockType::Picture,
            Self::Reserved(raw) => BlockType::Reserved(raw.kind),
        }
    }
    pub(super) fn write(&self, w: &mut ByteWriter<'_>) -> Result<(), FlacError> {
        match self {
            Self::Padding(n) => w.write_zeros(*n),
            Self::Application(app) => {
                w.write_slice(&app.id);
                w.write_slice(&app.data);
            }
            Self::SeekTable(points) => {
                for p in points {
                    p.write(w);
                }
            }
            Self::VorbisComment(tags) => tags.encode(w)?,
            Self::CueSheet(cue) => cue.encode(w)?,
            Self::Picture(picture) => picture.encode(w)?,
            Self::Reserved(raw) => w.write_slice(&raw.data),
        }
        Ok(())
    }
}
