use std::{io, string};

use thiserror::Error;
use wire_codec::WireCodecError;

use crate::amf3::{self};

#[derive(Error, Debug)]
pub enum AmfError {
    #[error("IO error: {0}")]
    Io(#[from] io::Error),
    #[error("wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("invalid utf8 data: {0}")]
    InvalidUtf8(#[from] string::FromUtf8Error),
    #[error("unsupported amf value marker: {marker}")]
    Unsupported { marker: u8 },
    #[error("unknown marker: {marker}")]
    Unknown { marker: u8 },
    #[error("unknown version: {version}")]
    UnknownVersion { version: f64 },
    #[error("index of reference out of range, index: {index}")]
    OutOfRangeReference { index: usize },
    #[error("circular reference not supported, index: {index}")]
    CircularReference { index: usize },
    #[error("AMF container nesting limit exceeded")]
    NestingTooDeep,
    #[error("AMF inspection value limit exceeded")]
    InspectionLimit,
    #[error("AMF expanded value budget exceeded")]
    ExpansionLimit,
    #[error("unexpected timezone in amf0: offset: {offset}")]
    UnexpectedTimeZone { offset: i16 },
    #[error("invalid value for a unix date: {milliseconds}")]
    InvalidDate { milliseconds: f64 },
    #[error("Unsupported externalizable data, name: {name}")]
    UnsupportedExternalizable { name: String },
    #[error("u29 value out of range, value: {value}")]
    U29OutOfRange { value: u32 },
    #[error("size value out of range, value: {value}")]
    SizeOutOfRange { value: usize },
    #[error("trait: {entries:?}, sealed_count: {sealed_count}")]
    Amf3TraitInvalid {
        entries: Vec<(String, amf3::Value)>,
        sealed_count: usize,
    },
}

pub type AmfResult<T> = Result<T, AmfError>;
