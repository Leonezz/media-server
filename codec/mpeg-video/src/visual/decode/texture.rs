//! The run-level reader has already validated the last position. Both
//! modes scatter in scan order and use the same spatial reconstruction.
use super::quant::Quantiser;
use crate::{
    VideoError, VideoResult,
    raster::MacroblockMut,
    transform::{self, ALTERNATE_VERTICAL},
    visual::{block::Block, picture::Macroblock},
};
use codec_dct::{AREA, ZIG_ZAG};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

pub(super) fn unpack(block: Option<&Block>, scan: &[usize; AREA]) -> [i16; AREA] {
    let mut levels = [0; AREA];
    if let Some(block) = block {
        let mut pos = 0;
        if let Some(dc) = block.dc() {
            levels[0] = dc.delta();
            pos = 1;
        }
        // Block construction has already checked each run against AREA.
        for event in block.coefficients() {
            pos += usize::from(event.run());
            levels[scan[pos]] = event.level().get();
            pos += 1;
        }
    }
    levels
}

pub(super) fn add(
    target: &mut MacroblockMut<'_>,
    mb: &Macroblock,
    index: usize,
    input: &[i16; AREA],
) -> VideoResult<()> {
    let at = target.address();
    target
        .add_block(
            mb.dct_type().unwrap_or(false),
            index as u8,
            transform::inverse(input),
        )
        .ctx(VideoError::Block, |e| {
            frame!("mpeg_video.block", row = at.row, column = at.column, index)
                .with_reason(e.diagnostic())
        })
}

pub(super) fn inter(
    target: &mut MacroblockMut<'_>,
    mb: &Macroblock,
    vertical: bool,
    quantiser: &Quantiser,
) -> VideoResult<()> {
    let scan = if vertical {
        &ALTERNATE_VERTICAL
    } else {
        &ZIG_ZAG
    };
    for (index, block) in mb.blocks().iter().enumerate() {
        if block.is_some() {
            let levels = unpack(block.as_ref(), scan);
            let input = quantiser.inter(&levels, mb.quant());
            add(target, mb, index, &input)?;
        }
    }
    Ok(())
}
