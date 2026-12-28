//! Non-scalable H.262 reconstruction. A slice is the reset boundary for
//! DC and scale state. ResidualSlice exposes signed blocks, while
//! Decoder returns complete visible component planes.
mod frame;
mod grid;
mod motion;
mod picture;
mod quant;
mod references;
mod residual;

use std::fmt;

use bytes::Buf;
use wire_codec::WireDecodeWith;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::slice::{Macroblock, NonScalable, Prediction, Slice};
use crate::{VideoError, VideoResult};

pub use super::block::Plane;
pub use frame::{DecodedFrame, Decoder, PictureInfo};
pub use motion::Direction;
pub use quant::Quantisers;
pub use residual::Residual;

use residual::Predictors;

/// One complete slice, with coefficients for coded blocks only. A missing
/// inter block has zero residual everywhere (§7.5.1), including at [7,7].
pub struct ResidualSlice<'a> {
    syntax: Slice,
    blocks: Vec<Box<[Residual<'a>]>>,
}

impl fmt::Debug for ResidualSlice<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResidualSlice")
            .field("syntax", &self.syntax)
            .finish_non_exhaustive()
    }
}

impl<'a> ResidualSlice<'a> {
    /// Decode exactly one slice using the caller's active picture and
    /// quantisation matrices. A failed slice exposes no partial result.
    pub fn decode(
        input: impl Buf + Clone,
        context: NonScalable<'_>,
        tables: &'a Quantisers,
    ) -> VideoResult<Self> {
        tables.check(context.chroma)?;
        let coding = context.coding;
        let mut predictors = Predictors::try_new(coding.intra_dc_precision)?;
        let syntax = Slice::decode_with_exact(input, context)?;
        let row = syntax.row();
        let mut scale = syntax.quantiser_scale_code;
        let mut blocks = Vec::with_capacity(syntax.macroblocks().len());
        for mb in syntax.macroblocks() {
            if mb.increment() > 1 || mb.macroblock_type.prediction() != Prediction::Intra {
                predictors.reset();
            }
            if let Some(next) = mb.quantiser_scale_code {
                scale = next;
            }
            let column = mb.column();
            let mut coded = Vec::with_capacity(mb.blocks().count());
            for (index, block) in mb.blocks() {
                let residual = predictors
                    .recover(block, index, coding, scale, tables)
                    .ctx(VideoError::Block, |e| {
                        frame!("mpeg_video.block", row, column, index).with_reason(e.diagnostic())
                    })?;
                coded.push(residual);
            }
            blocks.push(coded.into_boxed_slice());
        }
        Ok(Self { syntax, blocks })
    }

    pub fn syntax(&self) -> &Slice {
        &self.syntax
    }

    /// Transmission order, retaining the original indices and address
    /// gaps. No inferred skipped macroblocks are inserted in the syntax.
    pub fn macroblocks(&self) -> impl ExactSizeIterator<Item = (&Macroblock, &[Residual<'a>])> {
        self.syntax
            .macroblocks()
            .iter()
            .zip(self.blocks.iter().map(AsRef::as_ref))
    }
}
