//! ITU-T T.81, compressed image interchange syntax.
//!
//! A parser owns one SOI through EOI. No table, frame or restart state
//! carries over to the next image. Coordinates refer to physical bytes
//! in the supplied image, including byte stuffing in entropy segments.
mod color;
#[cfg(feature = "decode")]
pub mod decode;
mod error;
mod header;
mod image;
mod jfif;
mod marker;
mod segment;
mod tables;

pub use color::{Adobe, AdobeTransform, ColorInterpretation, OtherTransform};
pub use error::{JpegError, JpegResult};
pub use header::{FrameComponent, FrameHeader, Precision, Sampling, ScanComponent, ScanHeader};
pub use image::JpegImage;
pub use jfif::{DensityUnits, Jfif};
pub use marker::Marker;
pub use segment::{EntropySegment, Lines, Payload, RestartInterval, Segment, SegmentData};
pub use tables::{HuffmanClass, HuffmanTable, QuantizationTable, QuantizerPrecision, TableId};
