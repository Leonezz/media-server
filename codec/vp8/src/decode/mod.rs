//! State for one VP8 elementary stream, RFC 6386 §§5–19.
//!
//! Each call receives one externally delimited frame. Build the decoded
//! picture, probability model, segment map and reference plan privately.
//! Only a successful frame (including a hidden frame) can replace history.
mod control;
mod filter;
mod inspect;
mod parameters;
mod picture;
mod prediction;
mod predictor;
mod syntax;
#[cfg(test)]
mod tests;
mod tokens;
mod transform;

use std::sync::Arc;

use tokio_util::bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, WireCodecError, WireDecodeWith, WireInspectWith,
};

use crate::{
    bool_decoder::Vp8BoolDecoder,
    errors::Vp8CodecError,
    frame::{Vp8ColorSpace, Vp8Frame, Vp8FrameHeader, Vp8FrameKind, Vp8KeyFrameHeader, Vp8Version},
};

use control::{Context, Control, Refresh};
use filter::Edges;
use inspect::Recording;
use picture::{Geometry, Tile};
use prediction::Neighbors;
use syntax::Syntax;

pub use inspect::{Block, CaptureMode, Inspection, ProbeError, References, Sample, SecondOrder};
pub use picture::{Component, Picture, Plane};
pub use prediction::{Direction, Intra, Luma, Motion, MotionComponent, Prediction, Split, Vector};
pub use predictor::{Read, Tap};
pub use transform::{Quantizer, SCAN};

type Bool = Vp8BoolDecoder<Bytes>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reference {
    Last,
    Golden,
    Altref,
}

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("VP8 frame header: {0}")]
    Header(#[from] Vp8CodecError),
    #[error("VP8 partition: {0}")]
    Wire(#[from] WireCodecError),
    #[error("VP8 interframe requires a decoded keyframe")]
    NeedKeyframe,
    #[error("VP8 arithmetic partition ran out of bits")]
    Truncated,
    #[error("reserved VP8 color space")]
    ColorSpace,
    #[error("VP8 picture {width}×{height} exceeds the decoded sample limit")]
    Dimensions { width: u16, height: u16 },
    #[error(
        "VP8 macroblock {macroblock}{} has {component:?} motion {value} outside the quarter-pixel range",
        .subblock.map_or_else(String::new, |n| format!(", subblock {n}"))
    )]
    MotionVector {
        macroblock: u32,
        subblock: Option<u8>,
        component: MotionComponent,
        value: i32,
    },
    #[error("reserved VP8 copy mode for {0:?}")]
    InvalidCopy(Reference),
    #[error("VP8 decode cancelled")]
    Cancelled,
}

struct History<Id> {
    size: Geometry,
    context: Context,
    segments: Vec<u8>,
    sources: [Arc<Picture>; 3],
    origins: [Id; 3],
}

pub struct Decoder<Id = ()> {
    history: Option<History<Id>>,
}

impl<Id> Default for Decoder<Id> {
    fn default() -> Self {
        Self { history: None }
    }
}

impl<Id> Decoder<Id> {
    pub fn new() -> Self {
        Self::default()
    }
}

pub struct FrameRequest<'a, 'b, Id> {
    pub decoder: &'a mut Decoder<Id>,
    pub origin: Id,
    pub capture: CaptureMode,
    pub cancelled: &'b mut dyn FnMut() -> bool,
}

pub struct Decoded<Id> {
    pub header: Vp8FrameHeader,
    /// Hidden pictures update the decoder but never produce an output.
    pub picture: Option<Arc<Picture>>,
    pub references: References<Id>,
    pub inspection: Option<Inspection>,
}

impl<Id: Copy> WireDecodeWith<FrameRequest<'_, '_, Id>> for Decoded<Id> {
    type Error = DecodeError;
    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: FrameRequest<'_, '_, Id>,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl<Id: Copy> WireInspectWith<FrameRequest<'_, '_, Id>> for Decoded<Id> {
    type Error = DecodeError;
    const SCHEMA: &'static StructSchema = &Syntax::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        ctx: FrameRequest<'_, '_, Id>,
    ) -> Result<Self, Self::Error> {
        if (ctx.cancelled)() {
            return Err(DecodeError::Cancelled);
        }
        // Keep the same paths as Vp8Frame even when the caller only
        // requests one compressed field inside a larger container.
        let header = Vp8FrameHeader::decode_uncompressed(c)?;
        c.scope(Vp8Frame::F.compressed_data, |c| {
            let mut control = header.control_partition(c)?;
            let mut tokens = Vec::new();
            let result = ctx.read(header, c, &mut control, &mut tokens);
            // Mount committed partitions even when a later read failed.
            control.finish(c);
            for reader in tokens {
                reader.finish(c);
            }
            result
        })
    }
}

fn read_partitions(
    c: &mut impl ByteCursor,
    n: usize,
    streams: &mut Vec<Bool>,
) -> Result<(), DecodeError> {
    let f = Syntax::F;
    let mut sizes = [0; 8];
    for (index, len) in sizes[..n - 1].iter_mut().enumerate() {
        *len = c.u24_le_indexed(f.partition_size, index as u32)? as usize;
    }
    for (index, &declared) in sizes[..n].iter().enumerate() {
        let len = if index + 1 == n {
            c.remaining()
        } else {
            declared
        };
        let (data, trace) = c.take_partition(f.token_partition, Some(index as u32), len)?;
        streams.push(Bool::from_partition(data, trace));
    }
    Ok(())
}

impl<Id: Copy> FrameRequest<'_, '_, Id> {
    fn read(
        self,
        mut header: Vp8FrameHeader,
        c: &mut impl ByteCursor,
        b: &mut Bool,
        streams: &mut Vec<Bool>,
    ) -> Result<Decoded<Id>, DecodeError> {
        let previous = if header.is_keyframe() {
            None
        } else {
            self.decoder.history.as_ref()
        };
        let size = match &mut header.kind {
            Vp8FrameKind::Key(key) => {
                key.read_color(b);
                if b.exhausted() {
                    return Err(DecodeError::Truncated);
                }
                if key.color_space == Some(Vp8ColorSpace::Reserved1) {
                    b.invalid(Vp8KeyFrameHeader::F.color_space, "reserved VP8 color space");
                    return Err(DecodeError::ColorSpace);
                }
                Geometry::new(key.width.get(), key.height.get())
            }
            Vp8FrameKind::Inter => Ok(previous.ok_or(DecodeError::NeedKeyframe)?.size),
        };
        let initial = previous.map(|h| h.context).unwrap_or_default();
        let mut context = initial;
        let ctl = Control::read(b, header.is_keyframe(), &mut context)?;
        // The compressed header is bounded and independent of plane
        // storage. Keep it inspectable even when the picture is too large.
        let size = size?;
        c.scope(Vp8Frame::F.token_partitions, |c| {
            read_partitions(c, ctl.partitions, streams)
        })?;
        if (self.cancelled)() {
            return Err(DecodeError::Cancelled);
        }
        let sources = previous.map(|h| &h.sources);
        let mut frame = Frame {
            size,
            version: header.version,
            ctl: &ctl,
            context: &context,
            sources,
            pixels: Picture::new(size),
            segments: previous.map_or_else(|| vec![0; size.count()], |h| h.segments.clone()),
            edges: Vec::with_capacity(if ctl.filter.enabled { size.count() } else { 0 }),
            used: [false; 3],
            recording: Recording::start(self.capture, size),
        };
        frame.rows(b, streams, self.cancelled)?;
        let Frame {
            mut pixels,
            segments,
            edges,
            used,
            recording,
            ..
        } = frame;
        let mut inspection =
            recording.map(|r| r.before_filter(&header, ctl.filter, size, sources, &pixels));
        ctl.filter.apply(
            &mut pixels,
            size,
            &edges,
            header.is_keyframe(),
            self.cancelled,
        )?;
        if (self.cancelled)() {
            return Err(DecodeError::Cancelled);
        }
        let picture = Arc::new(pixels);
        if ctl.filter.enabled
            && let Some(inspection) = &mut inspection
        {
            inspection.after_filter(&picture);
        }
        let prior = previous.map_or([None; 3], |h| h.origins.map(Some));
        let mut next = [self.origin; 3];
        let mut slots = std::array::from_fn(|_| picture.clone());
        if let Some(old) = previous {
            for (i, plan) in ctl.refresh.into_iter().enumerate() {
                if let Refresh::Previous(from) = plan {
                    next[i] = old.origins[from as usize];
                    slots[i] = old.sources[from as usize].clone();
                }
            }
        }
        if !ctl.save_probabilities {
            context.probabilities = initial.probabilities;
        }
        self.decoder.history = Some(History {
            size,
            context,
            segments,
            sources: slots,
            origins: next,
        });
        Ok(Decoded {
            header,
            picture: header.show_frame.then_some(picture),
            references: References { prior, next, used },
            inspection,
        })
    }
}

struct Frame<'a> {
    size: Geometry,
    version: Vp8Version,
    ctl: &'a Control,
    context: &'a Context,
    sources: Option<&'a [Arc<Picture>; 3]>,
    pixels: Picture,
    segments: Vec<u8>,
    edges: Vec<Edges>,
    used: [bool; 3],
    recording: Option<Recording>,
}

impl Frame<'_> {
    fn block(
        &mut self,
        index: usize,
        neighbors: &Neighbors,
        b: &mut Bool,
    ) -> Result<Block, DecodeError> {
        let f = Syntax::F;
        let ctl = self.ctl;
        let start = b.shifted_bits() as u32;
        if let Some([split, low, high]) = ctl.map_update {
            let upper = b.flag(f.segment_id_msb, split);
            let bit = b.flag(f.segment_id_lsb, if upper { high } else { low });
            self.segments[index] = u8::from(upper) * 2 + u8::from(bit);
        }
        let segment = ctl.segmentation.then_some(self.segments[index]);
        let group = usize::from(segment.unwrap_or(0));
        let skip = ctl.skip.map(|rate| b.flag(f.mb_skip_coeff, rate));
        let prediction =
            neighbors.read(b, ctl, &self.context.probabilities, self.size.at(index))?;
        Ok(Block {
            control: [start, b.shifted_bits() as u32],
            segment,
            skip,
            prediction,
            quantizer: ctl.quantizers[group],
            level: ctl.filter.level(group, prediction),
        })
    }

    fn rows(
        &mut self,
        b: &mut Bool,
        streams: &mut [Bool],
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<(), DecodeError> {
        let mut above = vec![Prediction::default(); self.size.columns];
        let mut top = vec![tokens::Edge::default(); self.size.columns];
        for y in 0..self.size.rows {
            if stop() {
                return Err(DecodeError::Cancelled);
            }
            let tokens = &mut streams[y % streams.len()];
            let mut neighbors = Neighbors::default();
            let mut left = tokens::Edge::default();
            for x in 0..self.size.columns {
                let index = y * self.size.columns + x;
                let address = Some(index as u32);
                neighbors.above = above[x];
                let block = b.scope(Syntax::F.macroblock, address, |b| {
                    self.block(index, &neighbors, b)
                })?;
                if b.exhausted() {
                    return Err(DecodeError::Truncated);
                }
                neighbors.diagonal = neighbors.above;
                neighbors.left = block.prediction;
                above[x] = block.prediction;
                let separate_dc = block.prediction.separate_dc();
                let (levels, any) = if block.skip == Some(true) {
                    tokens::skip(&mut top[x], &mut left, separate_dc)
                } else {
                    tokens.scope(Syntax::F.macroblock, address, |reader| {
                        tokens::read(
                            reader,
                            &self.context.probabilities,
                            &mut top[x],
                            &mut left,
                            separate_dc,
                        )
                    })
                };
                if tokens.exhausted() {
                    return Err(DecodeError::Truncated);
                }
                self.paint(index, block, &levels)?;
                if self.ctl.filter.enabled {
                    self.edges.push(Edges {
                        level: block.level,
                        internal: !separate_dc || any,
                    });
                }
                if let Some(r) = &mut self.recording {
                    r.record(index, block, &levels);
                }
            }
        }
        Ok(())
    }

    fn paint(
        &mut self,
        index: usize,
        block: Block,
        levels: &tokens::Levels,
    ) -> Result<(), DecodeError> {
        let source = if let Some(reference) = block.reference() {
            let slot = reference as usize;
            self.used[slot] = true;
            Some(&self.sources.ok_or(DecodeError::NeedKeyframe)?[slot])
        } else {
            None
        };
        let pos = self.size.at(index);
        let dc = block.second_order(levels);
        for i in 0..24 {
            let tile = Tile::from_index(pos, i);
            let plane = &mut self.pixels.planes[tile.component as usize];
            let src = source.map_or(&*plane, |pic| pic.plane(tile.component));
            let predictor =
                predictor::predict(src, tile, block.prediction, self.version, None, |_| {});
            let residual = transform::cosine(block.coefficients(levels, dc.as_ref(), i));
            let values = reconstruct(predictor.pixels, residual);
            for (row, chunk) in values.as_chunks::<4>().0.iter().enumerate() {
                let a = (tile.y + row) * plane.stride + tile.x;
                plane.data[a..a + 4].copy_from_slice(chunk);
            }
        }
        Ok(())
    }
}

fn reconstruct(predicted: [u8; 16], residual: [i16; 16]) -> [u8; 16] {
    std::array::from_fn(|i| (i32::from(predicted[i]) + i32::from(residual[i])).clamp(0, 255) as u8)
}
