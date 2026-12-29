//! Reconstruct a single combined, rectangular, intra-coded VOP.
//! Configuration comes from the active VOL. No container boundaries,
//! guessed timestamps or application-owned buffers enter prediction.
mod prediction;
mod quant;

use super::{
    CodedPlane, CodingType, Layer, Plane,
    picture::{Combined, Macroblock, Picture, Texture},
};
use crate::{
    VideoError, VideoResult,
    error::unsupported,
    raster::{Address, FrameLayout, Image, RowAlignment, Sampling, Scan},
};
use bytes::Buf;
use prediction::Predictors;
use quant::Quantiser;
use std::{fmt, sync::Arc};
use wire_codec::{ByteReader, WireDecodeWith};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

pub use crate::raster::Plane as ComponentPlane;

/// Prepared syntax, allocation limits and quantisation for one active VOL.
pub struct Decoder {
    context: Combined,
    layout: FrameLayout,
    quantiser: Quantiser,
}

impl fmt::Debug for Decoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Decoder")
            .field("context", &self.context)
            .finish_non_exhaustive()
    }
}

impl TryFrom<&Layer> for Decoder {
    type Error = VideoError;

    fn try_from(layer: &Layer) -> VideoResult<Self> {
        let (context, tools) = Combined::prepare(layer)?;
        let layout = FrameLayout::try_new(
            context.dimensions(),
            RowAlignment::Macroblock,
            Sampling::Yuv420,
        )?;
        Ok(Self {
            context,
            layout,
            quantiser: Quantiser::prepare(tools.matrices.as_ref()),
        })
    }
}

/// A complete, display-cropped 8-bit Y/Cb/Cr 4:2:0 picture.
#[derive(Clone)]
pub struct DecodedFrame {
    header: Plane,
    size: (u16, u16),
    image: Arc<Image>,
}

impl fmt::Debug for DecodedFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecodedFrame")
            .field("header", &self.header)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl DecodedFrame {
    pub fn header(&self) -> &Plane {
        &self.header
    }
    pub fn dimensions(&self) -> (u16, u16) {
        self.size
    }
    pub fn visible_rows(&self, plane: ComponentPlane) -> impl ExactSizeIterator<Item = &[u8]> {
        self.image.visible_rows(plane)
    }
}

impl Decoder {
    /// Decode exactly one VOP, starting at its start code. An uncoded
    /// VOP has no independent picture and cannot produce a frame here.
    pub fn decode(
        &self,
        raw: impl Buf + Clone,
        mut cancelled: impl FnMut() -> bool,
    ) -> VideoResult<DecodedFrame> {
        if cancelled() {
            return Err(VideoError::Cancelled);
        }
        let draft = Draft {
            decoder: self,
            cancelled,
            image: None,
            predictors: Predictors::new(self.context.columns()),
        };
        DecodedFrame::decode_with_exact(raw, draft)
    }
}

/// This owner never outlives one decode attempt. Wait for the first
/// complete macroblock before allocating a potentially large image.
struct Draft<'a, F> {
    decoder: &'a Decoder,
    cancelled: F,
    image: Option<Image>,
    predictors: Predictors,
}

impl<F: FnMut() -> bool> Texture for Draft<'_, F> {
    fn begin(&mut self, kind: CodingType) -> VideoResult<()> {
        if kind != CodingType::Intra {
            return Err(unsupported("vop_coding_type", u8::from(kind)));
        }
        Ok(())
    }

    fn macroblock(
        &mut self,
        coded: &CodedPlane,
        packet_start: u32,
        index: u32,
        mb: Macroblock,
    ) -> VideoResult<()> {
        if (self.cancelled)() {
            return Err(VideoError::Cancelled);
        }
        let image = self
            .image
            .get_or_insert_with(|| self.decoder.layout.allocate());
        let columns = usize::from(self.decoder.context.columns());
        let row = index as usize / columns;
        let column = index as usize % columns;
        let vertical = coded
            .interlace
            .is_some_and(|flags| flags.alternate_vertical_scan_flag);
        let mut target = image
            .macroblock(Address {
                scan: Scan::Frame,
                row,
                column,
            })
            .ctx(VideoError::Macroblock, |e| {
                frame!("mpeg_video.macroblock", row, column).with_reason(e.diagnostic())
            })?;
        self.predictors.reconstruct(
            &mut target,
            &mb,
            packet_start,
            vertical,
            &self.decoder.quantiser,
        )
    }
}

impl<F: FnMut() -> bool> WireDecodeWith<Draft<'_, F>> for DecodedFrame {
    type Error = VideoError;
    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        mut draft: Draft<'_, F>,
    ) -> VideoResult<Self> {
        let context = draft.decoder.context;
        let header = Picture::read_into(reader, context, &mut draft)?;
        let image = draft.image.ok_or_else(|| unsupported("vop_coded", 0u8))?;
        if (draft.cancelled)() {
            return Err(VideoError::Cancelled);
        }
        Ok(Self {
            header,
            size: context.dimensions(),
            image: Arc::new(image),
        })
    }
}
