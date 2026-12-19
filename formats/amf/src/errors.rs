use std::{io, str::Utf8Error};

use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason};

#[derive(Error, Debug)]
pub enum AmfError {
    #[error("IO error: {0}")]
    Io(#[from] io::Error),
    #[error("wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("invalid utf8 data: {0}")]
    InvalidUtf8(#[from] Utf8Error),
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
    #[error("unsupported AMF externalizable class ({name_bytes} bytes)")]
    UnsupportedExternalizable { name_bytes: usize },
    #[error("u29 value out of range, value: {value}")]
    U29OutOfRange { value: u32 },
    #[error("size value out of range, value: {value}")]
    SizeOutOfRange { value: usize },
    #[error("AMF trait declares {sealed_count} sealed fields but has {entry_count} entries")]
    Amf3TraitInvalid {
        entry_count: usize,
        sealed_count: usize,
    },
}

impl Diagnostic for AmfError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Io(ref error) => return error.diagnostic(),
            Self::Wire(ref error) => return error.diagnostic(),
            Self::InvalidUtf8(error) => {
                reason!("amf.invalid_utf8", valid_up_to = error.valid_up_to())
            }
            Self::Unsupported { marker } => reason!("amf.unsupported", marker),
            Self::Unknown { marker } => reason!("amf.unknown_marker", marker),
            Self::UnknownVersion { .. } => reason!("amf.unknown_version"),
            Self::OutOfRangeReference { index } => reason!("amf.bad_reference", index),
            Self::CircularReference { index } => reason!("amf.circular_reference", index),
            Self::NestingTooDeep => reason!("amf.depth_limit"),
            Self::InspectionLimit => reason!("amf.inspection_limit"),
            Self::ExpansionLimit => reason!("amf.expansion_limit"),
            Self::UnexpectedTimeZone { offset } => reason!("amf.timezone", offset),
            Self::InvalidDate { .. } => reason!("amf.invalid_date"),
            Self::UnsupportedExternalizable { name_bytes } => {
                reason!("amf.externalizable", name_bytes)
            }
            Self::U29OutOfRange { value } => reason!("amf.u29_overflow", value),
            Self::SizeOutOfRange { value } => reason!("amf.size_overflow", value),
            Self::Amf3TraitInvalid {
                entry_count,
                sealed_count,
            } => reason!("amf.invalid_trait", entry_count, sealed_count),
        })
    }
}

pub type AmfResult<T> = Result<T, AmfError>;
