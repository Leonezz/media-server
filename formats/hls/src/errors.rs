//! Error types and result alias for `hls-formats`.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum HlsFormatError {
    #[error("wire codec error: {0}")]
    Wire(#[from] wire_codec::WireCodecError),
    #[error("format error: {0}")]
    Fmt(#[from] std::fmt::Error),
    #[error("missing #EXTM3U header on first non-empty line")]
    MissingHeader,
    #[error("invalid HLS tag `{tag}`: {detail}")]
    InvalidTag { tag: &'static str, detail: String },
    #[error("invalid attribute `{name}`: {detail}")]
    InvalidAttribute { name: String, detail: String },
    #[error("missing required attribute `{name}` on {tag}")]
    MissingAttribute {
        tag: &'static str,
        name: &'static str,
    },
    #[error("invalid numeric value in `{context}`: {detail}")]
    InvalidNumber {
        context: &'static str,
        detail: String,
    },
    #[error("playlist mixes master and media playlist tags")]
    MixedPlaylistType,
    #[error("unexpected end of playlist while expecting URI after {tag}")]
    UnexpectedEof { tag: &'static str },
}

pub type HlsFormatResult<T> = Result<T, HlsFormatError>;
