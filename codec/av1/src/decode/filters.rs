//! AV1 frame wrap-up (§7.4). The decoded picture buffer holds the restored
//! reference. Film grain is synthesized only on a separate display surface.

use std::sync::Arc;

use super::{
    Frame, Plane,
    tiles::{Tile, TileError},
};
use crate::{headers::FrameHeader, seq::Av1SequenceHeader};

mod cdef;
mod deblock;
mod grain;
mod restoration;
mod tables;
#[cfg(test)]
mod tests;
mod upscale;

pub use upscale::Upscale;

#[derive(Default, Debug, Clone)]
pub struct Stages {
    pub deblocked: Option<Arc<Frame>>,
    pub enhanced: Option<Arc<Frame>>,
    pub upscaled: Option<Arc<Frame>>,
}

fn check_cancelled(cancelled: &mut dyn FnMut() -> bool) -> Result<(), TileError> {
    if cancelled() {
        Err(TileError::Cancelled)
    } else {
        Ok(())
    }
}

fn clip(value: i32, depth: u8) -> u16 {
    value.clamp(0, (1 << depth) - 1) as u16
}

fn rounded(value: i32, bits: u8) -> i32 {
    if bits == 0 {
        value
    } else {
        (value + (1 << (bits - 1))) >> bits
    }
}

pub(super) fn apply(
    sequence: &Av1SequenceHeader,
    header: &FrameHeader,
    tiles: &[Tile],
    mut frame: Frame,
    capture: bool,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<(Arc<Frame>, Stages), TileError> {
    check_cancelled(cancelled)?;
    let color = &sequence.color_config;
    if !color.subsampling_x
        || !color.subsampling_y
        || frame.bit_depth != color.bit_depth.as_u8()
        || (frame.width, frame.height) != (header.width, header.height)
    {
        return Err(TileError::Invalid(
            "loop filter surface does not match the frame",
        ));
    }
    let mut stages = Stages::default();
    let deblock = header.loop_filter.level[..2] != [0, 0];
    if deblock {
        deblock::run(header, tiles, &mut frame, cancelled)?;
    }
    let deblocked = Arc::new(frame);
    if deblock && capture {
        stages.deblocked = Some(deblocked.clone());
    }
    let enhanced = if sequence.tools.enable_cdef && !header.coded_lossless && !header.allow_intrabc
    {
        cdef::run(header, tiles, &deblocked, cancelled)?
    } else {
        None
    };
    let enhanced = if let Some(filtered) = enhanced {
        let output = Arc::new(filtered);
        if capture {
            stages.enhanced = Some(output.clone());
        }
        output
    } else {
        deblocked.clone()
    };
    let upscale = header.superres_denom != 8;
    let same_source = Arc::ptr_eq(&deblocked, &enhanced);
    let upscaled = if upscale {
        let scaled = Arc::new(upscale::run(&enhanced, header, cancelled)?);
        if capture {
            stages.upscaled = Some(scaled.clone());
        }
        scaled
    } else {
        enhanced.clone()
    };
    if !tiles
        .iter()
        .flat_map(|t| &t.restoration)
        .any(|unit| unit.kind != 0)
    {
        return Ok((upscaled, stages));
    }
    // The unscaled surfaces can be released as each branch finishes.
    // Captured stages retain their own Arc only on explicit inspection.
    drop(enhanced);
    let boundaries = if same_source {
        upscaled.clone()
    } else if upscale {
        Arc::new(upscale::run(&deblocked, header, cancelled)?)
    } else {
        deblocked.clone()
    };
    drop(deblocked);
    let restored = restoration::run(header, tiles, &boundaries, &upscaled, cancelled)?;
    Ok((Arc::new(restored), stages))
}

pub(super) fn display(
    sequence: &Av1SequenceHeader,
    header: &FrameHeader,
    reference: &Arc<Frame>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<Arc<Frame>, TileError> {
    check_cancelled(cancelled)?;
    let Some(grain) = &header.grain else {
        return Ok(reference.clone());
    };
    Ok(Arc::new(grain::run(sequence, grain, reference, cancelled)?))
}
