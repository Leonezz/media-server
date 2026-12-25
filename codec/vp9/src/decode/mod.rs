//! Stateful VP9 reconstruction, WebM VP9 Bitstream & Decoding Process
//! Specification v0.7. One request owns one externally delimited frame.
//! The four entropy contexts, mode grid and eight reference slots are
//! published together only after the last tile has been reconstructed.
mod boolean;
mod control;
mod filter;
mod modes;
mod motion;
mod picture;
mod prediction;
mod probabilities;
mod residual;
mod syntax;
mod tables;
#[cfg(test)]
mod tests;
mod tiles;
mod transform;

use std::sync::Arc;

use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, WireCodecError, WireDecodeWith, WireInspectWith,
};

use crate::{
    errors::Vp9CodecError,
    header::{
        CodedFrame, FrameStart, Vp9ColorConfig, Vp9Frame, Vp9FrameHeader, Vp9FrameHeaderKind,
    },
};

use control::{Filter, Header, Settings};
pub use picture::{
    BLOCK_8X8, Block, Capture, Cell, Frame, FramePlane, Inspection, MiInfo, Mv, SampleError,
    Samples,
};
pub use prediction::{Prediction, Read, Source, Tap};
use probabilities::Model;
pub use residual::{scan, transform_type};
use syntax::Syntax;

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("VP9 frame header: {0}")]
    Header(#[from] Vp9CodecError),
    #[error("VP9 bitstream: {0}")]
    Wire(#[from] WireCodecError),
    #[error("VP9 chroma block {width}×{height} has an invalid aspect ratio")]
    ChromaBlock { width: usize, height: usize },
    #[error("VP9 reference slot {0} is empty")]
    MissingReference(u8),
    #[error("VP9 reference color format does not match the frame")]
    ReferenceFormat,
    #[error("VP9 reference scale is outside the permitted range")]
    Scale,
    #[error("VP9 picture {width}×{height} exceeds the decoded sample limit")]
    Dimensions { width: usize, height: usize },
    #[error("VP9 compressed header is empty")]
    EmptyHeader,
    #[error("nonzero VP9 arithmetic marker")]
    Marker,
    #[error("invalid VP9 padding")]
    Padding,
    #[error("VP9 arithmetic partition ran out of bits")]
    Truncated,
    #[error("invalid VP9 motion vector at ({x}, {y})")]
    Motion { x: usize, y: usize },
    #[error("VP9 dequantized coefficient exceeds signed transform precision")]
    Coefficient,
    #[error("VP9 decode cancelled")]
    Cancelled,
}

#[derive(Default)]
struct Previous {
    color: Vp9ColorConfig,
    width: usize,
    height: usize,
    shown: bool,
    key: bool,
    grid: Vec<MiInfo>,
    segments: Vec<u8>,
}

/// The state needed for reading later headers and arithmetic partitions.
/// Reference dimensions and color survive here, without any pixel surfaces.
#[derive(Default)]
pub struct SyntaxReader {
    frames: [Option<picture::Reference>; 8],
    // A saved default model costs no heap allocation. Distinguish it from
    // a context that has never been initialized by save_probs.
    initialized_contexts: u8,
    contexts: [Option<Box<Model>>; 4],
    settings: Settings,
    previous: Previous,
}

pub struct Decoder<Id = ()> {
    reader: SyntaxReader,
    frames: [Option<Arc<Frame>>; 8],
    origins: [Option<Id>; 8],
}

impl<Id> Default for Decoder<Id> {
    fn default() -> Self {
        Self {
            frames: Default::default(),
            origins: Default::default(),
            reader: SyntaxReader::default(),
        }
    }
}

impl<Id> Decoder<Id> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn origin(&self, slot: u8) -> Option<&Id> {
        self.origins.get(usize::from(slot))?.as_ref()
    }
}

pub struct FrameRequest<'a, 'b, Id> {
    pub decoder: &'a mut Decoder<Id>,
    /// Ignored for a show-existing-frame command.
    pub origin: Id,
    pub capture: Capture,
    pub cancelled: &'b mut dyn FnMut() -> bool,
}

pub struct Decoded<Id> {
    pub header: Vp9FrameHeader,
    /// A hidden candidate is retained for inspection and reference use.
    /// A redisplay shares the original allocation and has no new block map.
    pub frame: Arc<Frame>,
    pub before: [Option<Id>; 8],
    pub after: [Option<Id>; 8],
    pub used_slots: u8,
    pub inspection: Option<Inspection>,
}

impl<Id: Copy> WireDecodeWith<FrameRequest<'_, '_, Id>> for Decoded<Id> {
    type Error = DecodeError;

    fn decode_with<B: Buf + Clone>(
        c: &mut ByteReader<B>,
        ctx: FrameRequest<'_, '_, Id>,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(c, ctx)
    }
}

impl<Id: Copy> WireInspectWith<FrameRequest<'_, '_, Id>> for Decoded<Id> {
    type Error = DecodeError;
    const SCHEMA: &'static StructSchema = &Vp9Frame::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        ctx: FrameRequest<'_, '_, Id>,
    ) -> Result<Self, Self::Error> {
        let d = ctx.decoder;
        let render = Render {
            frames: &d.frames,
            capture: ctx.capture,
            unit_bytes: c.remaining(),
        };
        let (parsed, output) = d.reader.read(c, Some(render), ctx.cancelled)?;
        let Output { frame, inspection } = output.expect("decoding requested a surface");
        let before = d.origins;
        let mask = parsed.header.refresh_frame_flags();
        refresh(&mut d.frames, mask, &frame);
        refresh(&mut d.origins, mask, &ctx.origin);
        Ok(Decoded {
            header: parsed.header,
            frame,
            before,
            after: d.origins,
            used_slots: parsed.used_slots,
            inspection,
        })
    }
}

fn refresh<T: Clone>(slots: &mut [Option<T>; 8], mask: u8, value: &T) {
    for (i, slot) in slots.iter_mut().enumerate() {
        if mask & (1 << i) != 0 {
            *slot = Some(value.clone());
        }
    }
}

pub struct SyntaxRequest<'a, 'b> {
    pub reader: &'a mut SyntaxReader,
    pub cancelled: &'b mut dyn FnMut() -> bool,
}

/// One complete frame, including the reference slots actually used by
/// its coded blocks. A show-existing instruction uses no new prediction.
#[derive(Debug)]
pub struct ParsedFrame {
    pub header: Vp9FrameHeader,
    pub used_slots: u8,
}

impl WireDecodeWith<SyntaxRequest<'_, '_>> for ParsedFrame {
    type Error = DecodeError;

    fn decode_with<B: Buf + Clone>(
        c: &mut ByteReader<B>,
        ctx: SyntaxRequest<'_, '_>,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(c, ctx)
    }
}

impl WireInspectWith<SyntaxRequest<'_, '_>> for ParsedFrame {
    type Error = DecodeError;
    const SCHEMA: &'static StructSchema = &Vp9Frame::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        ctx: SyntaxRequest<'_, '_>,
    ) -> Result<Self, Self::Error> {
        Ok(ctx.reader.read(c, None, ctx.cancelled)?.0)
    }
}

struct Render<'a> {
    frames: &'a [Option<Arc<Frame>>; 8],
    capture: Capture,
    unit_bytes: usize,
}

struct Output {
    frame: Arc<Frame>,
    inspection: Option<Inspection>,
}

impl SyntaxReader {
    fn read(
        &mut self,
        c: &mut impl ByteCursor,
        render: Option<Render<'_>>,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<(ParsedFrame, Option<Output>), DecodeError> {
        if cancelled() {
            return Err(DecodeError::Cancelled);
        }
        match FrameStart::read_wire(c)? {
            FrameStart::Existing(header) => {
                let Vp9FrameHeaderKind::ShowExistingFrame {
                    frame_to_show_map_idx: slot,
                } = header.kind
                else {
                    unreachable!("redisplay")
                };
                let frame = self.frames[usize::from(slot)]
                    .as_ref()
                    .ok_or(DecodeError::MissingReference(slot))?;
                if header.profile != frame.profile {
                    return Err(DecodeError::ReferenceFormat);
                }
                let output = if let Some(render) = render {
                    let frame = render.frames[usize::from(slot)]
                        .as_ref()
                        .ok_or(DecodeError::MissingReference(slot))?;
                    Some(Output {
                        frame: Arc::clone(frame),
                        inspection: None,
                    })
                } else {
                    None
                };
                Ok((
                    ParsedFrame {
                        header,
                        used_slots: 0,
                    },
                    output,
                ))
            }
            FrameStart::Coded(start) => c.scope(Vp9Frame::F.coded_frame, |c| {
                self.coded(c, start, render, cancelled)
            }),
        }
    }

    fn coded(
        &mut self,
        c: &mut impl ByteCursor,
        start: CodedFrame,
        render: Option<Render<'_>>,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<(ParsedFrame, Option<Output>), DecodeError> {
        let mut settings = self.settings;
        // Even a fully populated segmentation, filter and reference header
        // is smaller than 128 bytes. The cursor commits only actual fields.
        let h = c.msb_prefix::<128, _, _, _, _>(Vp9Frame::F.uncompressed_header, |b| {
            Header::read(
                start,
                b,
                &self.frames,
                self.previous.color,
                self.initialized_contexts,
                &mut settings,
            )
        })?;
        let mut model = if h.reset_mask & (1 << h.context) != 0 {
            Box::default()
        } else {
            self.contexts[h.context].clone().unwrap_or_default()
        };
        let coding = boolean::partition(
            c,
            Syntax::F.compressed_header,
            None,
            h.compressed_size,
            |b| model.compressed(b, &h),
        )?;
        let previous = &self.previous;
        let same_size = (previous.width, previous.height) == (h.width, h.height);
        let independent = h.intra || h.resilient || !same_size;
        let grid = if !independent && previous.shown {
            previous.grid.as_slice()
        } else {
            &[]
        };
        let segments = if independent {
            &[][..]
        } else {
            previous.segments.as_slice()
        };
        let refs = h.ref_frame_idx.map(|i| {
            if h.intra {
                None
            } else {
                self.frames[usize::from(i)]
            }
        });
        let surface = render.map(|render| picture::Surface::new(&h, render));
        let mut candidate =
            tiles::Picture::new(&h, coding, &mut model, refs, grid, segments, surface);
        candidate.decode(c, cancelled)?;
        let tiles::Picture {
            surface,
            grid,
            used_slots,
            ..
        } = candidate;
        let output = if let Some(picture::Surface {
            mut frame,
            recording,
            refs,
        }) = surface
        {
            let inspection = recording.finish(&frame, refs);
            filter::apply(&mut frame, &grid, &h.filter, cancelled)?;
            Some(Output {
                frame: Arc::new(frame),
                inspection,
            })
        } else {
            None
        };
        if cancelled() {
            return Err(DecodeError::Cancelled);
        }
        // No fallible work remains. Both entry points publish the same
        // entropy, segmentation, motion and reference metadata here.
        self.initialized_contexts |= h.reset_mask;
        for (i, context) in self.contexts.iter_mut().enumerate() {
            if h.reset_mask & (1 << i) != 0 {
                *context = None;
            }
        }
        if h.refresh_context {
            model.finish(&h, previous.key);
            self.contexts[h.context] = Some(model);
        }
        refresh(
            &mut self.frames,
            h.summary.refresh_frame_flags(),
            &picture::Reference::from(&h),
        );
        if h.segmentation.update {
            self.previous.segments = grid.iter().map(|m| m.segment_id).collect();
        } else if independent {
            self.previous.segments.clear();
        }
        self.previous.grid = grid;
        self.previous.color = h.color;
        self.previous.width = h.width;
        self.previous.height = h.height;
        self.previous.key = h.summary.is_keyframe();
        self.previous.shown = h.summary.shown();
        self.settings = settings;
        Ok((
            ParsedFrame {
                header: h.summary,
                used_slots,
            },
            output,
        ))
    }
}
