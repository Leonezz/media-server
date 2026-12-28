//! Independent, bounded Huffman DCT reconstruction. No external tables,
//! resampling or colour-space assumptions are applied to the components.
mod block;
mod entropy;
mod error;
mod huffman;
mod idct;
mod layout;
mod page;
mod plan;
mod scan;
mod trace;

use std::fmt;

use bytes::Bytes;
use wire_codec::WireDecode;

use crate::JpegImage;

pub use entropy::{AdditionalBits, Correction};
pub use error::{DecodeError, DecodeResult};
pub use huffman::Codeword;
pub use page::inspect;
pub use trace::{BlockScan, BlockTrace, Token};

use codec_dct::SIDE;
use plan::Plan;

pub struct DecodedImage {
    pub image: JpegImage,
    /// Component planes, in frame-header order at their native resolutions.
    pub planes: Vec<Plane>,
}

pub struct Plane {
    pub width: usize,
    pub height: usize,
    pub samples: Vec<u16>,
}

impl fmt::Debug for Plane {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Plane")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for DecodedImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecodedImage")
            .field("process", &self.image.process())
            .field("precision", &self.image.frame().precision)
            .field("planes", &self.planes)
            .finish_non_exhaustive()
    }
}

/// Parsed syntax bound to the original bytes. A consumer can reject an
/// unrepresentable output layout before any coefficient planes are allocated.
pub struct CodedImage {
    raw: Bytes,
    image: JpegImage,
}

impl fmt::Debug for CodedImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodedImage")
            .field("bytes", &self.raw.len())
            .field("dimensions", &self.image.dimensions())
            .field("process", &self.image.process())
            .finish_non_exhaustive()
    }
}

impl CodedImage {
    pub fn parse(raw: Bytes, cancelled: &mut dyn FnMut() -> bool) -> DecodeResult<Self> {
        if cancelled() {
            return Err(DecodeError::Cancelled);
        }
        let image = JpegImage::decode_exact(raw.clone())?;
        Ok(Self { raw, image })
    }

    pub fn image(&self) -> &JpegImage {
        &self.image
    }

    pub fn decode(self, cancelled: &mut dyn FnMut() -> bool) -> DecodeResult<DecodedImage> {
        reconstruct(self, cancelled)
    }
}

/// Decode one entire picture. A failure never returns partially decoded planes.
pub fn decode(raw: Bytes, cancelled: &mut dyn FnMut() -> bool) -> DecodeResult<DecodedImage> {
    CodedImage::parse(raw, cancelled)?.decode(cancelled)
}

fn reconstruct(
    CodedImage { raw, image }: CodedImage,
    cancelled: &mut dyn FnMut() -> bool,
) -> DecodeResult<DecodedImage> {
    let plan = Plan::prepare(&image)?;
    let precision = image.frame().precision;
    let coefficients = scan::read(&raw, &plan, precision, scan::Request::Picture, cancelled)?;
    let mut planes = Vec::with_capacity(coefficients.len());
    for ((layout, quantizer), input) in plan.planes.into_iter().zip(coefficients) {
        if cancelled() {
            return Err(DecodeError::Cancelled);
        }
        let (width, height) = (layout.width, layout.height);
        let mut samples = vec![0; width * height];
        for (by, row) in input.blocks.chunks_exact(layout.padded.cols).enumerate() {
            let y = by * SIDE;
            if y >= height {
                break;
            }
            if cancelled() {
                return Err(DecodeError::Cancelled);
            }
            for (bx, block) in row.iter().take(width.div_ceil(SIDE)).enumerate() {
                let x = bx * SIDE;
                let n = SIDE.min(width - x);
                let output = idct::reconstruct(block, quantizer.table, precision);
                for (v, pixels) in output.iter().take(height - y).enumerate() {
                    let offset = (y + v) * width + x;
                    samples[offset..offset + n].copy_from_slice(&pixels[..n]);
                }
            }
        }
        planes.push(Plane {
            width,
            height,
            samples,
        });
    }
    Ok(DecodedImage { image, planes })
}

/// Replay the same entropy grammar for one sample in native component
/// coordinates. Only that block retains a history of source bit ranges.
pub fn trace_block(
    raw: Bytes,
    component_id: u8,
    x: usize,
    y: usize,
    cancelled: &mut dyn FnMut() -> bool,
) -> DecodeResult<BlockTrace> {
    let CodedImage { raw, image } = CodedImage::parse(raw, cancelled)?;
    let plan = Plan::prepare(&image)?;
    let component = image
        .frame()
        .components
        .iter()
        .position(|c| c.id == component_id)
        .ok_or_else(|| error::invalid("component_id", component_id))?;
    let (layout, quantizer) = plan.planes[component];
    if x >= layout.width || y >= layout.height {
        return Err(error::invalid("point_outside_component", component_id));
    }
    let (block_x, block_y) = (x / SIDE, y / SIDE);
    let block = block_y * layout.padded.cols + block_x;
    let mut target = trace::Target {
        component,
        block,
        scans: Vec::new(),
    };
    let coefficients = scan::read(
        &raw,
        &plan,
        image.frame().precision,
        scan::Request::Block(&mut target),
        cancelled,
    )?;
    Ok(BlockTrace {
        component: component_id,
        block_x,
        block_y,
        table_segment: quantizer.segment.clone(),
        precision: image.frame().precision,
        quantization: quantizer.table.clone(),
        coefficients: coefficients[component].blocks[block],
        scans: target.scans,
    })
}
