use std::io;

use thiserror::Error;
use wire_codec::WireCodecError;

use crate::fourcc::FourCC;

#[derive(Debug, Error)]
pub enum Mp4FormatError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),

    #[error("wire codec error: {0}")]
    Wire(#[from] WireCodecError),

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

    #[error("size overflow while encoding {0}")]
    SizeOverflow(&'static str),
}

pub type Mp4FormatResult<T> = Result<T, Mp4FormatError>;
