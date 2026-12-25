use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason};

#[derive(Debug, thiserror::Error)]
pub enum MatroskaError {
    #[error("invalid Matroska element {id:#x}")]
    Invalid { id: u32 },
    #[error("duplicate Matroska element {id:#x}")]
    Duplicate { id: u32 },
    #[error("missing required Matroska element {id:#x}")]
    Missing { id: u32 },
    #[error("element {id:#x} is not allowed here")]
    Unexpected { id: u32 },
    #[error("unsupported EBML or Matroska document version")]
    Version,
    #[error("unsupported EBML document type")]
    DocType,
    #[error("Matroska limit exceeded for {what} (maximum {limit})")]
    Limit { what: &'static str, limit: usize },
    #[error("cannot read the Matroska field")]
    Wire(#[from] WireCodecError),
    #[error("invalid EBML marker in {first:#04x}, maximum width {maximum} bytes")]
    Width { first: u8, maximum: u8 },
    #[error("reserved or nonminimal element ID {id:#x}")]
    ElementId { id: u32 },
    #[error("unknown size on element {id:#x}")]
    UnknownSize { id: u32 },
    #[error("block track number must be positive")]
    TrackZero,
    #[error("reserved block bits are set")]
    ReservedFlags,
    #[error("lacing requires two or more frames")]
    SingleFrameLace,
    #[error("the lacing header exceeds the {limit} byte budget")]
    LaceBudget { limit: usize },
    #[error("invalid size of laced frame {index}")]
    LaceSize { index: usize },
    #[error("{bytes} payload bytes cannot be split into {count} equal frames")]
    UnevenLace { bytes: usize, count: usize },
}

impl Diagnostic for MatroskaError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Invalid { id } => reason!("matroska.invalid", id = *id),
            Self::Duplicate { id } => reason!("matroska.duplicate", id = *id),
            Self::Missing { id } => reason!("matroska.missing", id = *id),
            Self::Unexpected { id } => reason!("matroska.unexpected", id = *id),
            Self::Version => reason!("matroska.version"),
            Self::DocType => reason!("matroska.doc_type"),
            Self::Limit { what, limit } => {
                reason!("matroska.limit", resource = *what, limit = *limit)
            }
            Self::Wire(e) => return e.diagnostic(),
            Self::Width { first, maximum } => {
                reason!("matroska.vint", first = *first, maximum = *maximum)
            }
            Self::ElementId { id } => reason!("matroska.element_id", id = *id),
            Self::UnknownSize { id } => reason!("matroska.unknown_size", id = *id),
            Self::TrackZero => reason!("matroska.track_number"),
            Self::ReservedFlags => reason!("matroska.reserved_flags"),
            Self::SingleFrameLace => reason!("matroska.single_frame_lace"),
            Self::LaceBudget { limit } => reason!("matroska.lace_budget", bytes = *limit),
            Self::LaceSize { index } => reason!("matroska.lace_size", index = *index),
            Self::UnevenLace { bytes, count } => {
                reason!("matroska.uneven_lace", bytes = *bytes, count = *count)
            }
        })
    }
}
