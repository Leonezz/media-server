use std::io;

use thiserror::Error;

#[cfg(feature = "av2")]
use codec_av2::errors::Av2CodecError;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason};

use crate::fourcc::FourCC;

#[derive(Debug, Error)]
pub enum Mp4FormatError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),

    #[error("wire codec error: {0}")]
    Wire(#[from] WireCodecError),

    #[cfg(feature = "av2")]
    #[error("invalid au2C capability: {0}")]
    Av2Capability(#[source] Av2CodecError),

    #[cfg(feature = "av2")]
    #[error("AV2 OBU {index} at byte {offset} in {box_type}: {source}")]
    Av2Obu {
        box_type: FourCC,
        index: u32,
        offset: usize,
        #[source]
        source: Av2CodecError,
    },

    #[error("a zero box size is only permitted at the top level of a file")]
    OpenEndedChild,

    #[error("invalid box size {size} for {box_type} (header size {header_size})")]
    InvalidBoxSize {
        box_type: FourCC,
        size: u64,
        header_size: u64,
    },

    #[error("box {box_type} truncated: expected {expected} bytes, got {actual}")]
    BoxTruncated {
        box_type: FourCC,
        expected: u64,
        actual: u64,
    },

    #[error("unexpected box type: expected {expected}, got {actual}")]
    UnexpectedBoxType { expected: FourCC, actual: FourCC },

    #[error("missing required box {child} inside {parent}")]
    MissingRequiredBox { parent: FourCC, child: FourCC },

    #[error("unsupported version {version} for box {box_type}")]
    UnsupportedVersion { box_type: FourCC, version: u8 },

    #[error("invalid MPEG-4 descriptor tag {tag:#04x}: {reason}")]
    InvalidDescriptor { tag: u8, reason: String },

    #[error("invalid field {field} in box {box_type}: {reason}")]
    InvalidField {
        box_type: FourCC,
        field: &'static str,
        reason: String,
    },

    #[error("invalid UTF-8 in {box_type}.{field}: {source}")]
    InvalidUtf8 {
        box_type: FourCC,
        field: &'static str,
        #[source]
        source: std::str::Utf8Error,
    },

    #[error("size overflow while encoding {0}")]
    SizeOverflow(&'static str),
}

pub type Mp4FormatResult<T> = Result<T, Mp4FormatError>;

impl Diagnostic for Mp4FormatError {
    fn diagnostic(&self) -> Option<Reason> {
        // Unknown FourCCs are untrusted bytes. Emit their big-endian numeric values.
        Some(match *self {
            Self::Io(ref error) => return error.diagnostic(),
            Self::Wire(ref error) => return error.diagnostic(),
            #[cfg(feature = "av2")]
            Self::Av2Capability(_) => reason!("mp4.av2_capability"),
            #[cfg(feature = "av2")]
            Self::Av2Obu {
                box_type,
                index,
                offset,
                ..
            } => reason!("mp4.av2_obu", fourcc = box_type.to_be_u32(), index, offset),
            Self::OpenEndedChild => reason!("mp4.open_ended_child"),
            Self::InvalidBoxSize {
                box_type,
                size,
                header_size,
            } => reason!(
                "mp4.invalid_box_size",
                fourcc = box_type.to_be_u32(),
                size,
                header_size
            ),
            Self::BoxTruncated {
                box_type,
                expected,
                actual,
            } => reason!(
                "mp4.truncated_box",
                fourcc = box_type.to_be_u32(),
                expected,
                actual
            ),
            Self::UnexpectedBoxType { expected, actual } => reason!(
                "mp4.unexpected_box",
                expected = expected.to_be_u32(),
                actual = actual.to_be_u32()
            ),
            Self::MissingRequiredBox { parent, child } => reason!(
                "mp4.missing_box",
                parent = parent.to_be_u32(),
                child = child.to_be_u32()
            ),
            Self::UnsupportedVersion { box_type, version } => reason!(
                "mp4.unsupported_version",
                fourcc = box_type.to_be_u32(),
                version
            ),
            Self::InvalidDescriptor { tag, .. } => reason!("mp4.invalid_descriptor", tag),
            Self::InvalidField {
                box_type, field, ..
            } => reason!("mp4.invalid_field", fourcc = box_type.to_be_u32(), field),
            Self::InvalidUtf8 {
                box_type,
                field,
                source,
            } => reason!(
                "mp4.invalid_utf8",
                fourcc = box_type.to_be_u32(),
                field,
                field_byte_offset = source.valid_up_to()
            ),
            Self::SizeOverflow(_) => reason!("mp4.size_overflow"),
        })
    }
}
