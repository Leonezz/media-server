//! EBML and Matroska/WebM syntax. Element and frame extents refer to
//! the original document. Codec interpretation belongs to the caller.
mod block;
mod document;
mod element;
mod error;
mod fields;
mod reader;
mod record;
mod track;
mod vint;
mod wrappers;

pub use block::{Block, BlockKind, Lacing};
pub use document::{DocType, Document, Info, SizeLimit};
pub use element::ElementHeader;
pub use error::MatroskaError;
pub use fields::ExtraElement;
pub use reader::{Located, ReadError, Reader};
pub use record::{ClusterTimestamp, Frames, Record, Value};
pub use track::{AlphaMode, Audio, Colour, OtherAlphaMode, Track, VVC_CODEC_ID, Video};
pub use wrappers::{
    Addition, CipherMode, Compression, CompressionAlgorithm, ContentEncoding, ContentEncodings,
    EncodingScope, EncodingType, Encryption, EncryptionAlgorithm,
};

type Result<T> = std::result::Result<T, MatroskaError>;

#[cfg(test)]
mod tests;
