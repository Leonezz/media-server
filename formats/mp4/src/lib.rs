//! Strongly-typed ISO BMFF / MP4 container boxes and MPEG-4 descriptors.
//!
//! Covers ISO/IEC 14496-12 (ISOBMFF), ISO/IEC 14496-14 & 14496-1 (`esds`),
//! ISO/IEC 14496-15 (`avc1`/`avc3`/`hvc1`/`hev1`), AV1-ISOBMFF (`av01`),
//! AV2-ISOBMFF draft (`av02`/`au02`), registered VVC entries with opaque `vvcC`,
//! VPCodec-ISOBMFF (`vp08`/`vp09`), and Opus-in-ISOBMFF (`Opus`).

pub mod box_type;
pub mod boxes;
pub mod descriptors;
pub mod errors;
pub mod fourcc;
pub mod header;
pub mod inspect;
pub mod mp4_box;
