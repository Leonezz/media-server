//! §§6.4.10, 7.20. Restoration and guided detail still require
//! independent sample extensions at interior tile edges.

use super::DecodeError;
use crate::frame::{Av2FrameInfo, Av2RestorationType};

pub(super) fn check(info: &Av2FrameInfo) -> Result<(), DecodeError> {
    let Some(tiles) = &info.tile_info else {
        return Ok(());
    };
    let grid = tiles.grid();
    if grid.tile_count() == 1 {
        return Ok(());
    }

    let Some(tools) = &info.tools else {
        return Ok(());
    };
    // §7.20.2 clips restoration and guided detail taps to the tile.
    // Block enable maps are entropy-coded, not available at admission.
    if tools.restoration.as_ref().is_some_and(|lr| {
        lr.planes
            .iter()
            .any(|p| p.restoration_type != Av2RestorationType::None)
    }) {
        return Err(DecodeError::Unsupported(
            "tile-independent loop restoration",
        ));
    }
    if tools.gdf.is_some() {
        return Err(DecodeError::Unsupported("tile-independent GDF"));
    }
    Ok(())
}
