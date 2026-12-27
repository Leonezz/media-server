//! Strongly-typed ISO BMFF / MP4 container boxes and MPEG-4 descriptors.
//!
//! Covers ISO/IEC 14496-12 (ISOBMFF), ISO/IEC 14496-14 & 14496-1 (`esds`),
//! ISO/IEC 14496-15 (`avc1`/`avc3`/`hvc1`/`hev1`), AV1-ISOBMFF (`av01`),
//! registered VVC entries with opaque `vvcC`, VPCodec-ISOBMFF (`vp08`/`vp09`),
//! and Opus-in-ISOBMFF (`Opus`).
//!
//! The default `av2` feature parses `av02` and `au02` using the AV2-ISOBMFF draft.
//! Without it, both sample entries round-trip as `SampleEntry::Unknown`.

#[cfg(feature = "av2")]
pub mod av2_codec;
pub mod box_type;
pub mod boxes;
pub mod codec_descriptor;
pub mod descriptors;
pub mod errors;
pub mod fourcc;
pub mod header;
pub mod inspect;
pub mod mp4_box;
