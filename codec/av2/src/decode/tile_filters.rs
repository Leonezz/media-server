//! §6.4.10. The pinned rav2d parses disable_loopfilters_across_tiles
//! but its filters still have access to adjacent tiles. Check the actual
//! picture grid and effective controls before any references are updated.

use super::DecodeError;
use crate::frame::{Av2FrameInfo, Av2RestorationType};

pub(super) fn check(info: &Av2FrameInfo, bit_depth: u8) -> Result<(), DecodeError> {
    let Some(tiles) = &info.tile_info else {
        return Ok(());
    };
    let grid = tiles.grid();
    if grid.tile_count() == 1 {
        return Ok(());
    }

    // §7.16 applies both passes to output-only TIP pictures. They have
    // no entropy-coded tile groups or ordinary frame tools.
    if info
        .tip_filter
        .is_some_and(|t| t.apply_deblocking_filter_tip)
    {
        return Err(DecodeError::Unsupported("tile-independent TIP deblocking"));
    }
    let Some(tools) = &info.tools else {
        return Ok(());
    };
    // §7.17.1 has separate luma passes but only one flag per chroma plane.
    if let Some(df) = &tools.deblocking {
        let [vertical, horizontal, u, v] = df.apply_deblocking_filter;
        if (vertical && grid.columns() > 1) || (horizontal && grid.rows() > 1) || u || v {
            return Err(DecodeError::Unsupported("tile-independent deblocking"));
        }
    }
    // §7.18.3 constrain() returns zero for a zero strength.
    if tools.cdef.as_ref().is_some_and(|cdef| {
        cdef.strengths.iter().any(|s| {
            s.cdef_y_pri_strength.unwrap_or(0) != 0
                || s.cdef_y_sec_strength != 0
                || s.cdef_uv_pri_strength.unwrap_or(0) != 0
                || s.cdef_uv_sec_strength.unwrap_or(0) != 0
        })
    }) {
        return Err(DecodeError::Unsupported("tile-independent CDEF"));
    }
    if tools
        .ccso
        .as_ref()
        .is_some_and(|ccso| ccso.crosses_tiles(grid, bit_depth))
    {
        return Err(DecodeError::Unsupported("tile-independent CCSO"));
    }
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
