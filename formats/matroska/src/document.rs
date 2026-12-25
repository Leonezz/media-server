//! Document type and time base. Size limits in the EBML header apply
//! to the document body, not to the header that declares them.
use wire_codec::{ByteCursor, WireSchema};

use crate::{MatroskaError as Error, Result, fields::*};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocType {
    Matroska,
    WebM,
}

impl wire_codec::InspectLabel for DocType {}

/// The only document-level parameter needed for reading subsequent records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizeLimit(pub(crate) u8);
impl Default for SizeLimit {
    fn default() -> Self {
        Self(8)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Document {
    pub kind: DocType,
    pub version: u64,
    pub read_version: u64,
    pub size_limit: SizeLimit,
}

#[derive(WireSchema)]
#[wire(spec = media_standards::RFC8794, syntax = "11.2", reference(spec = media_standards::RFC9559, role = constraint, clause = "4.3"))]
#[wire(name = "matroska_document")]
#[wire_transient(
    ebml_version,
    semantics = "11.2.2",
    doc = "Version of the EBML specification used to encode the document."
)]
#[wire_transient(
    ebml_read_version,
    semantics = "11.2.3",
    doc = "Minimum EBML reader version required to interpret the document."
)]
#[wire_transient(
    ebml_max_id_length,
    semantics = "11.2.4",
    doc = "Maximum encoded width of an Element ID in bytes."
)]
#[wire_transient(
    ebml_max_size_length,
    semantics = "11.2.5",
    doc = "Maximum encoded width of an Element Data Size in bytes."
)]
#[wire_transient(
    doc_type,
    semantics = "11.2.6",
    doc = "ASCII identifier of the document type that supplies the EBML body schema."
)]
#[wire_transient(
    doc_type_version,
    semantics = "11.2.7",
    doc = "Version of the document type used by the writer."
)]
#[wire_transient(
    doc_type_read_version,
    semantics = "11.2.8",
    doc = "Minimum document type version that a reader must support to read the document."
)]
struct Header;

pub(super) fn document(c: &mut impl ByteCursor) -> Result<Document> {
    let f = Header::F;
    let (mut ebml, mut read, mut id_len, mut size_len) = (None, None, None, None);
    let (mut kind, mut version, mut read_version) = (None, None, None);
    children(c, 8, |id, _, v| match id {
        0x4286 => once(
            &mut ebml,
            id,
            default_uint(v, f.ebml_version, id, 1, |n| n != 0)?,
        ),
        0x42f7 => once(
            &mut read,
            id,
            default_uint(v, f.ebml_read_version, id, 1, |n| n != 0)?,
        ),
        0x42f2 => once(
            &mut id_len,
            id,
            default_uint(v, f.ebml_max_id_length, id, 4, |n| n == 4)?,
        ),
        0x42f3 => once(
            &mut size_len,
            id,
            default_uint(v, f.ebml_max_size_length, id, 8, |n| (1..=8).contains(&n))?,
        ),
        0x4282 => once(
            &mut kind,
            id,
            map_string(v, f.doc_type, id, true, |s| match s {
                "matroska" => Ok(DocType::Matroska),
                "webm" => Ok(DocType::WebM),
                _ => Err(Error::DocType),
            })?,
        ),
        0x4287 => once(
            &mut version,
            id,
            default_uint(v, f.doc_type_version, id, 1, |n| n != 0)?,
        ),
        0x4285 => once(
            &mut read_version,
            id,
            default_uint(v, f.doc_type_read_version, id, 1, |n| n != 0)?,
        ),
        _ => extension(v),
    })?;
    let version = version.unwrap_or(1);
    let read_version = read_version.unwrap_or(1);
    if read.unwrap_or(1) != 1 || read_version > version || read_version > 4 {
        return Err(Error::Version);
    }
    Ok(Document {
        kind: required(kind, 0x4282)?,
        version,
        read_version,
        size_limit: SizeLimit(size_len.unwrap_or(8) as u8),
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct Info {
    /// Nanoseconds per segment tick.
    pub timestamp_scale: u64,
    /// Segment ticks, independent of any track's scaling factor.
    pub duration: Option<f64>,
}

#[derive(WireSchema)]
#[wire(spec = media_standards::RFC9559, syntax = "5.1.2")]
#[wire(name = "matroska_info")]
#[wire_transient(
    timestamp_scale,
    semantics = "5.1.2.9",
    doc = "Number of nanoseconds per Segment Tick."
)]
#[wire_transient(
    duration,
    semantics = "5.1.2.10",
    doc = "Presentation duration of the Segment in Segment Ticks."
)]
#[wire_transient(
    title,
    semantics = "5.1.2.12",
    doc = "Human-readable name of the Segment."
)]
#[wire_transient(
    muxing_app,
    semantics = "5.1.2.13",
    doc = "Name and version of the muxing library or application."
)]
#[wire_transient(
    writing_app,
    semantics = "5.1.2.14",
    doc = "Name and version of the application that created the file."
)]
#[wire_transient(
    date_utc,
    semantics = "5.1.2.11",
    doc = "Creation time of the Segment as a signed nanosecond offset from 2001-01-01 00:00:00 UTC."
)]
#[wire_transient(
    segment_uuid,
    semantics = "5.1.2.1",
    doc = "Binary 128-bit identifier that distinguishes this Segment from other Segments."
)]
struct SegmentFields;

pub(super) fn info(c: &mut impl ByteCursor, max: u8) -> Result<Info> {
    let f = SegmentFields::F;
    let (mut scale, mut duration) = (None, None);
    children(c, max, |id, _, v| {
        match id {
            0x2ad7b1 => once(
                &mut scale,
                id,
                default_uint(v, f.timestamp_scale, id, 1_000_000, |n| n > 0)?,
            )?,
            0x4489 => once(&mut duration, id, positive_float(v, f.duration, id)?)?,
            0x7ba9 => {
                string(v, f.title, id, false)?;
            }
            0x4d80 => {
                string(v, f.muxing_app, id, false)?;
            }
            0x5741 => {
                string(v, f.writing_app, id, false)?;
            }
            0x4461 => {
                if !matches!(v.remaining(), 0 | 8) {
                    return Err(Error::Invalid { id });
                }
                signed(v, f.date_utc, id)?;
            }
            0x73a4 => v.advance(f.segment_uuid, 16)?,
            _ => extension(v)?,
        }
        Ok(())
    })?;
    Ok(Info {
        timestamp_scale: scale.unwrap_or(1_000_000),
        duration,
    })
}
