//! Document type and time base. Size limits in the EBML header apply
//! to the document body, not to the header that declares them.
use wire_codec::{ByteCursor, WireSchema};

use crate::{MatroskaError as Error, Result, fields::*};

pub(super) const EBML_VERSION: u32 = 0x4286;
pub(super) const EBML_READ_VERSION: u32 = 0x42f7;
pub(super) const MAX_ID_LENGTH: u32 = 0x42f2;
pub(super) const MAX_SIZE_LENGTH: u32 = 0x42f3;
pub(super) const DOC_TYPE: u32 = 0x4282;
pub(super) const DOC_TYPE_VERSION: u32 = 0x4287;
pub(super) const DOC_TYPE_READ_VERSION: u32 = 0x4285;
pub(super) const TIMESTAMP_SCALE: u32 = 0x2ad7b1;
pub(super) const DURATION: u32 = 0x4489;
pub(super) const TITLE: u32 = 0x7ba9;
pub(super) const MUXING_APP: u32 = 0x4d80;
pub(super) const WRITING_APP: u32 = 0x5741;
pub(super) const DATE_UTC: u32 = 0x4461;
pub(super) const SEGMENT_UUID: u32 = 0x73a4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, wire_codec::InspectLabel)]
#[inspect(table = "ebml.doc_type", spec = media_standards::RFC8794, clause = "17.2")]
pub enum DocType {
    /// Document type required for a Matroska file.
    #[inspect(value = "matroska", spec = media_standards::RFC9559, clause = "4.3")]
    Matroska,
    /// The WebM spelling is reserved to the IETF in the EBML registry.
    #[inspect(value = "webm", status = reserved)]
    WebM,
}

/// The only document-level parameter needed for reading subsequent records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizeLimit(pub(crate) u8);
impl Default for SizeLimit {
    fn default() -> Self {
        Self(8)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::RFC8794, syntax = "11.2", reference(spec = media_standards::RFC9559, role = constraint, clause = "4.3"))]
#[wire(name = "matroska_document")]
pub struct Document {
    #[wire(
        domain = Numeric,
        semantics = "11.2.2",
        doc = "Version of the EBML specification used to encode the document."
    )]
    pub ebml_version: u64,
    #[wire(
        domain = Numeric,
        semantics = "11.2.3",
        doc = "Minimum EBML reader version required to interpret the document."
    )]
    pub ebml_read_version: u64,
    #[wire(
        domain = Numeric,
        semantics = "11.2.4",
        doc = "Maximum encoded width of an Element ID in bytes."
    )]
    pub ebml_max_id_length: u8,
    #[wire(
        values = DocType,
        rename = "doc_type",
        semantics = "11.2.6",
        doc = "ASCII identifier of the document type that supplies the EBML body schema."
    )]
    pub kind: DocType,
    #[wire(
        domain = Numeric,
        rename = "doc_type_version",
        semantics = "11.2.7",
        doc = "Version of the document type used by the writer."
    )]
    pub version: u64,
    #[wire(
        domain = Numeric,
        rename = "doc_type_read_version",
        semantics = "11.2.8",
        doc = "Minimum document type version that a reader must support to read the document."
    )]
    pub read_version: u64,
    #[wire(
        domain = Numeric,
        rename = "ebml_max_size_length",
        semantics = "11.2.5",
        doc = "Maximum encoded width of an Element Data Size in bytes."
    )]
    pub size_limit: SizeLimit,
}

pub(super) fn document(c: &mut impl ByteCursor, context: &mut Children) -> Result<Document> {
    let f = Document::F;
    let (mut ebml, mut read, mut id_len, mut size_len) = (None, None, None, None);
    let (mut kind, mut version, mut read_version) = (None, None, None);
    context.read(c, |id, _, v, child| match id {
        EBML_VERSION => once(
            &mut ebml,
            id,
            default_uint(v, f.ebml_version, id, 1, |n| n != 0)?,
        ),
        EBML_READ_VERSION => once(
            &mut read,
            id,
            default_uint(v, f.ebml_read_version, id, 1, |n| n != 0)?,
        ),
        MAX_ID_LENGTH => once(
            &mut id_len,
            id,
            default_uint(v, f.ebml_max_id_length, id, 4, |n| n == 4)?,
        ),
        MAX_SIZE_LENGTH => once(
            &mut size_len,
            id,
            default_uint(v, f.size_limit, id, 8, |n| (1..=8).contains(&n))?,
        ),
        DOC_TYPE => once(
            &mut kind,
            id,
            map_string(v, f.kind, id, true, |s| match s {
                "matroska" => Ok(DocType::Matroska),
                "webm" => Ok(DocType::WebM),
                _ => Err(Error::DocType),
            })?,
        ),
        DOC_TYPE_VERSION => once(
            &mut version,
            id,
            default_uint(v, f.version, id, 1, |n| n != 0)?,
        ),
        DOC_TYPE_READ_VERSION => once(
            &mut read_version,
            id,
            default_uint(v, f.read_version, id, 1, |n| n != 0)?,
        ),
        _ => child.extension(v),
    })?;
    let version = version.unwrap_or(1);
    let read_version = read_version.unwrap_or(1);
    if read.unwrap_or(1) != 1 || read_version > version || read_version > 4 {
        return Err(Error::Version);
    }
    Ok(Document {
        ebml_version: ebml.unwrap_or(1),
        ebml_read_version: read.unwrap_or(1),
        ebml_max_id_length: id_len.unwrap_or(4) as u8,
        kind: required(kind, DOC_TYPE)?,
        version,
        read_version,
        size_limit: SizeLimit(size_len.unwrap_or(8) as u8),
    })
}

#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(spec = media_standards::RFC9559, syntax = "5.1.2")]
#[wire(name = "matroska_info")]
pub struct Info {
    #[wire(domain = Numeric, semantics = "5.1.2.9", doc = "Number of nanoseconds per Segment Tick.")]
    pub timestamp_scale: u64,
    #[wire(
        domain = Numeric,
        semantics = "5.1.2.10",
        doc = "Presentation duration of the Segment in Segment Ticks."
    )]
    pub duration: Option<f64>,
    #[wire(domain = Text, semantics = "5.1.2.12", doc = "Human-readable name of the Segment.")]
    pub title: Option<String>,
    #[wire(
        domain = Text,
        semantics = "5.1.2.13",
        doc = "Name and version of the muxing library or application."
    )]
    pub muxing_app: Option<String>,
    #[wire(
        domain = Text,
        semantics = "5.1.2.14",
        doc = "Name and version of the application that created the file."
    )]
    pub writing_app: Option<String>,
    #[wire(
        domain = Numeric,
        semantics = "5.1.2.11",
        doc = "Creation time of the Segment as a signed nanosecond offset from 2001-01-01 00:00:00 UTC."
    )]
    pub date_utc: Option<i64>,
    #[wire(
        domain = Identifier,
        semantics = "5.1.2.1",
        doc = "Binary 128-bit identifier that distinguishes this Segment from other Segments."
    )]
    pub segment_uuid: Option<[u8; 16]>,
}

pub(super) fn info(c: &mut impl ByteCursor, context: &mut Children) -> Result<Info> {
    let f = Info::F;
    let (mut title, mut muxing_app, mut writing_app, mut date_utc, mut segment_uuid) =
        (None, None, None, None, None);
    let (mut scale, mut duration) = (None, None);
    context.read(c, |id, _, v, child| {
        match id {
            TIMESTAMP_SCALE => once(
                &mut scale,
                id,
                default_uint(v, f.timestamp_scale, id, 1_000_000, |n| n > 0)?,
            )?,
            DURATION => once(&mut duration, id, positive_float(v, f.duration, id)?)?,
            TITLE => {
                once(&mut title, id, string(v, f.title, id, false)?)?;
            }
            MUXING_APP => {
                once(&mut muxing_app, id, string(v, f.muxing_app, id, false)?)?;
            }
            WRITING_APP => {
                once(&mut writing_app, id, string(v, f.writing_app, id, false)?)?;
            }
            DATE_UTC => {
                if !matches!(v.remaining(), 0 | 8) {
                    return Err(Error::Invalid { id });
                }
                once(&mut date_utc, id, signed(v, f.date_utc, id)?)?;
            }
            SEGMENT_UUID => once(&mut segment_uuid, id, v.array(f.segment_uuid)?)?,
            _ => child.extension(v)?,
        }
        Ok(())
    })?;
    Ok(Info {
        timestamp_scale: scale.unwrap_or(1_000_000),
        duration,
        title,
        muxing_app,
        writing_app,
        date_utc,
        segment_uuid,
    })
}
