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
    header::{CodedFrame, FrameStart, Vp9Frame, Vp9FrameHeader, Vp9FrameHeaderKind, Vp9Profile},
};

use control::{Filter, Header, Settings};
pub use picture::{
    BLOCK_8X8, Block, Capture, Cell, Frame, FramePlane, Inspection, MiInfo, Mv, Samples,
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
    #[error("VP9 preview requires profile 0 or 2, received {0:?}")]
    UnsupportedProfile(Vp9Profile),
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
    #[error("nonzero VP9 padding")]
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
    width: usize,
    height: usize,
    shown: bool,
    key: bool,
    grid: Vec<MiInfo>,
    segments: Vec<u8>,
}

pub struct Decoder<Id = ()> {
    frames: [Option<Arc<Frame>>; 8],
    origins: [Option<Id>; 8],
    contexts: [Option<Box<Model>>; 4],
    settings: Settings,
    previous: Previous,
}

impl<Id> Default for Decoder<Id> {
    fn default() -> Self {
        Self {
            frames: Default::default(),
            origins: Default::default(),
            contexts: Default::default(),
            settings: Settings::default(),
            previous: Previous::default(),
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
        if (ctx.cancelled)() {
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
                if c.has_remaining() {
                    c.try_map_bytes(Vp9Frame::F.padding, c.remaining(), |bytes| {
                        if bytes.iter().any(|&byte| byte != 0) {
                            Err(DecodeError::Padding)
                        } else {
                            Ok(())
                        }
                    })?;
                }
                let frame = ctx.decoder.frames[usize::from(slot)]
                    .as_ref()
                    .ok_or(DecodeError::MissingReference(slot))?;
                if header.profile.allows_non_420()
                    || header.profile.is_high_bit_depth() != (frame.color.bit_depth.as_u8() > 8)
                {
                    return Err(DecodeError::ReferenceFormat);
                }
                Ok(Self {
                    header,
                    frame: Arc::clone(frame),
                    before: ctx.decoder.origins,
                    after: ctx.decoder.origins,
                    used_slots: 0,
                    inspection: None,
                })
            }
            FrameStart::Coded(start) => {
                c.scope(Vp9Frame::F.coded_frame, |c| ctx.reconstruct(c, start))
            }
        }
    }
}

impl<Id: Copy> FrameRequest<'_, '_, Id> {
    fn reconstruct(
        self,
        c: &mut impl ByteCursor,
        start: CodedFrame,
    ) -> Result<Decoded<Id>, DecodeError> {
        let d = self.decoder;
        let mut settings = d.settings;
        // Even a fully populated segmentation, filter and reference header
        // is smaller than 128 bytes. The cursor commits only actual fields.
        let h = c.msb_prefix::<128, _, _, _, _>(Vp9Frame::F.uncompressed_header, |b| {
            Header::read(start, b, &d.frames, &mut settings)
        })?;
        let mut model = if h.reset_mask & (1 << h.context) != 0 {
            Box::default()
        } else {
            d.contexts[h.context].clone().unwrap_or_default()
        };
        let coding = boolean::partition(
            c,
            Syntax::F.compressed_header,
            None,
            h.compressed_size,
            |b| model.compressed(b, &h),
        )?;
        let previous = &d.previous;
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
                d.frames[usize::from(i)].clone()
            }
        });
        let mut candidate =
            tiles::Picture::new(&h, coding, &mut model, refs, grid, segments, self.capture);
        candidate.decode(c, self.cancelled)?;
        let tiles::Picture {
            mut frame,
            grid,
            recording,
            refs,
            used_slots,
            ..
        } = candidate;
        let inspection = recording.finish(&frame, refs);
        if h.filter.level != 0 {
            filter::apply(&mut frame, &grid, &h.filter);
        }
        if (self.cancelled)() {
            return Err(DecodeError::Cancelled);
        }

        let frame = Arc::new(frame);
        let before = d.origins;
        for (i, context) in d.contexts.iter_mut().enumerate() {
            if h.reset_mask & (1 << i) != 0 {
                *context = None;
            }
        }
        if h.refresh_context {
            model.finish(&h, previous.key);
            d.contexts[h.context] = Some(model);
        }
        for (i, dst) in d.frames.iter_mut().enumerate() {
            if h.summary.refresh_frame_flags() & (1 << i) != 0 {
                *dst = Some(Arc::clone(&frame));
                d.origins[i] = Some(self.origin);
            }
        }
        if h.segmentation.update {
            d.previous.segments = grid.iter().map(|m| m.segment_id).collect();
        } else if independent {
            d.previous.segments.clear();
        }
        d.previous.grid = grid;
        d.previous.width = h.width;
        d.previous.height = h.height;
        d.previous.key = h.summary.is_keyframe();
        d.previous.shown = h.summary.shown();
        d.settings = settings;
        Ok(Decoded {
            header: h.summary,
            frame,
            before,
            after: d.origins,
            used_slots,
            inspection,
        })
    }
}
