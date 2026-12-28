//! Independent rectangular slices and tiles (§§6.5.1, 8.5.1 and 8.8.1). Keep
//! inter prediction in full-picture coordinates. Only the reconstructed
//! region of each slice and its refined temporal motion leave its walker.
use oxideav_h266::{
    alf::{AlfApsBinding, AlfConfig, AlfPicture, apply_alf_clipped},
    ctu::{CtuLayout, CtuWalker},
    inter::MotionField,
    reconstruct::PictureBuffer,
    tile_scan::TileScan,
};

use super::{DecodeError, Rect, Result, SliceType, StatefulSliceHeader};
use crate::{
    VvcChromaFormat,
    access::CodedPicture,
    decode::{self, FilterPlan, deblocking},
};

// §8.8.5.1. Apply the selected filters once after the entire deblocked
// picture has passed through SAO. The ALF primitive retains that input
// Y plane for CC-ALF, which updates the filtered Cb and Cr planes.
pub(super) fn filter_alf(
    frame: &mut PictureBuffer,
    picture: &AlfPicture,
    walker: &CtuWalker<'_, '_>,
    filters: &AlfApsBinding<'_>,
    scan: &TileScan,
    independent: bool,
) {
    let layout = walker.layout();
    let bounds = independent.then(|| {
        // §§8.8.5.5–6. The final tile may contain a partial CTU.
        let positions = |axis: &[u32], length| {
            axis.iter()
                .map(|&v| (v * layout.ctb_size_y).min(length))
                .collect::<Vec<_>>()
        };
        (
            positions(&scan.tile_col_bd_val, layout.pic_width_luma),
            positions(&scan.tile_row_bd_val, layout.pic_height_luma),
        )
    });
    let sh = walker.slice_header();
    let cfg = AlfConfig {
        alf_enabled: sh.sh_alf_enabled_flag,
        cb_enabled: sh.sh_alf_cb_enabled_flag,
        cr_enabled: sh.sh_alf_cr_enabled_flag,
        cc_cb_enabled: sh.sh_alf_cc_cb_enabled_flag,
        cc_cr_enabled: sh.sh_alf_cc_cr_enabled_flag,
        bit_depth: walker.sps().bit_depth_y(),
        ctb_log2_size_y: layout.ctb_log2_size_y,
        chroma_format_idc: u32::from(walker.sps().sps_chroma_format_idc),
    };
    apply_alf_clipped(
        frame,
        picture,
        &cfg,
        filters,
        bounds.as_ref().map(|(c, r)| (c.as_slice(), r.as_slice())),
    );
}

pub(super) struct Local {
    pub rect: Rect,
    pub layout: CtuLayout,
}

// §§6.4.4, 7.3.11.1 and 8.7.1. A CTU-aligned translation of the
// syntax grid preserves the coding tree, QG alignment and all available
// neighbours inside a tile (or a strip of one). The prediction walker
// stays full-sized so that MV refinement and collocated samples use
// absolute picture positions. A fresh walker per region leaves every
// other sample and spatial motion candidate marked unavailable.
pub(super) fn local_views<T>(
    au: &CodedPicture<'_, T>,
    layout: &CtuLayout,
    scan: &TileScan,
    slices: &[StatefulSliceHeader],
    plan: &decode::DecodePlan,
    require_tiles: bool,
) -> Result<Option<Vec<Local>>> {
    let config = au.config();
    let seq = config.sequence();
    let Some(grid) = &config.picture().grid else {
        return Ok(None);
    };
    let tiled = slices.len() == 1;
    let count = if tiled {
        config.picture().tile_count() as usize
    } else {
        slices.len()
    };
    // Only the subset reader traverses both trees of each intra CTU.
    // In particular, an optional block map cannot switch the reader.
    let sampling = &plan.sampling;
    let subsets = require_tiles && sampling.rows() == decode::RowSyntax::Subsets;
    let size = config.reference_geometry().coded_size();
    let allowed = deblocking::within_work_limit(size, count)
        || (subsets && deblocking::within_intra_column_work_limit(plan.filters, size, count));
    // Check crossing deblocking edges during reconstruction and defer
    // SAO to the assembled picture.
    let crossing = !deblocking::independent(au);
    let local_aps = plan.filters.local_aps(au);
    if (crossing && !require_tiles)
        || !allowed
        || decode::walker_sequence(config).is_err()
        || seq.sps_ibc_enabled_flag
        || (plan.filters != FilterPlan::DirectColumns && !decode::supports_local_filters(au))
        || slices.iter().any(|sh| {
            (!subsets
                && sh.sh_slice_type == SliceType::I
                && seq.sps_qtbtt_dual_tree_intra_flag == Some(true))
                || (!subsets && sh.sh_alf_enabled_flag)
                || (!local_aps && sh.sh_lmcs_used_flag)
        })
        || decode::check_buffers(config, sampling.shifts(), FilterPlan::Separate).is_err()
    {
        return Ok(None);
    }
    if !tiled
        && grid
            .rectangular_slices()
            .iter()
            .any(|r| r.width_in_tiles != 1 || r.height_in_tiles != 1)
    {
        return Ok(None);
    }
    let wpp = seq
        .prefix
        .sample_format
        .is_some_and(|f| f.sps_entropy_coding_sync_enabled_flag);
    let mut views = Vec::with_capacity(count);
    let mut push = |rect: Rect, sh: &StatefulSliceHeader| {
        if rect.height > layout.ctb_size_y
            && (wpp || sh.sh_sao_luma_used_flag || sh.sh_sao_chroma_used_flag)
            && !subsets
        {
            return false;
        }
        views.push(Local {
            rect,
            layout: CtuLayout {
                pic_width_luma: rect.width,
                pic_height_luma: rect.height,
                pic_width_in_ctbs_y: rect.width.div_ceil(layout.ctb_size_y),
                pic_height_in_ctbs_y: rect.height.div_ceil(layout.ctb_size_y),
                ..*layout
            },
        });
        true
    };
    if tiled {
        let sh = &slices[0];
        bounds(au, layout, scan, sh.pic_level_slice_idx)?;
        let mut cells = scan.ctb_addr_in_slice[0].iter().copied();
        for row in scan.tile_row_bd_val.windows(2) {
            for col in scan.tile_col_bd_val.windows(2) {
                let rect = pixels(layout, col[0], col[1], row[0], row[1])?;
                for y in row[0]..row[1] {
                    for x in col[0]..col[1] {
                        if cells.next() != Some(y * layout.pic_width_in_ctbs_y + x) {
                            return Err(DecodeError::InconsistentPicture);
                        }
                    }
                }
                if !push(rect, sh) {
                    return Ok(None);
                }
            }
        }
        if cells.next().is_some() || views.len() != count {
            return Err(DecodeError::InconsistentPicture);
        }
    } else {
        for sh in slices {
            if !push(bounds(au, layout, scan, sh.pic_level_slice_idx)?, sh) {
                return Ok(None);
            }
        }
    }
    Ok(Some(views))
}

// Match the backend's actual CTU dispatch to the assembler's resolved
// §6.5.1 rectangle, including implicit strips and tile-index deltas.
pub(super) fn bounds<T>(
    au: &CodedPicture<'_, T>,
    layout: &CtuLayout,
    scan: &TileScan,
    index: u32,
) -> Result<Rect> {
    let invalid = || DecodeError::InconsistentPicture;
    let rect = au
        .config()
        .picture()
        .grid
        .as_ref()
        .and_then(|g| g.rectangular_slices().get(index as usize))
        .ok_or_else(invalid)?;
    let col = rect.first_tile % scan.num_tile_columns;
    let left = *scan.tile_col_bd_val.get(col as usize).ok_or_else(invalid)?;
    let right = *scan
        .tile_col_bd_val
        .get((col + rect.width_in_tiles) as usize)
        .ok_or_else(invalid)?;
    let top = rect.top_in_ctus;
    let bottom = top + rect.height_in_ctus;
    let cells = scan
        .ctb_addr_in_slice
        .get(index as usize)
        .ok_or_else(invalid)?;
    let stride = layout.pic_width_in_ctbs_y;
    let rect = pixels(layout, left, right, top, bottom)?;
    if (right - left) * (bottom - top) != cells.len() as u32
        || cells.iter().any(|&rs| {
            !(left..right).contains(&(rs % stride)) || !(top..bottom).contains(&(rs / stride))
        })
    {
        return Err(invalid());
    }
    Ok(rect)
}

fn pixels(layout: &CtuLayout, left: u32, right: u32, top: u32, bottom: u32) -> Result<Rect> {
    if right > layout.pic_width_in_ctbs_y
        || bottom > layout.pic_height_in_ctbs_y
        || left >= right
        || top >= bottom
    {
        return Err(DecodeError::InconsistentPicture);
    }
    let size = layout.ctb_size_y;
    let (x, y) = (left * size, top * size);
    Ok(Rect {
        x,
        y,
        width: (right * size).min(layout.pic_width_luma) - x,
        height: (bottom * size).min(layout.pic_height_luma) - y,
    })
}

fn copy<T: Copy>(
    rect: Rect,
    unit: (u32, u32),
    stride: usize,
    from: &[T],
    into: &mut [T],
) -> Result<()> {
    let (sx, sy) = unit;
    let left = (rect.x / sx) as usize;
    let right = (rect.x + rect.width).div_ceil(sx) as usize;
    for y in rect.y / sy..(rect.y + rect.height).div_ceil(sy) {
        let row = y as usize * stride;
        let range = row + left..row + right;
        let src = from
            .get(range.clone())
            .ok_or(DecodeError::InconsistentPicture)?;
        into.get_mut(range)
            .ok_or(DecodeError::InconsistentPicture)?
            .copy_from_slice(src);
    }
    Ok(())
}

pub(super) fn samples(
    rect: Rect,
    chroma: VvcChromaFormat,
    from: &PictureBuffer,
    into: &mut PictureBuffer,
) -> Result<()> {
    for (i, (src, dst)) in [
        (&from.luma, &mut into.luma),
        (&from.cb, &mut into.cb),
        (&from.cr, &mut into.cr),
    ]
    .into_iter()
    .enumerate()
    {
        if i > 0 && chroma == VvcChromaFormat::Monochrome {
            break;
        }
        if src.stride != dst.stride {
            return Err(DecodeError::InconsistentPicture);
        }
        let units = if i == 0 { (1, 1) } else { chroma.units() };
        copy(rect, units, src.stride, &src.samples, &mut dst.samples)?;
    }
    Ok(())
}

pub(super) fn motion(
    rect: Rect,
    from: MotionField,
    retained: &mut Option<MotionField>,
) -> Result<()> {
    let Some(into) = retained else {
        *retained = Some(from);
        return Ok(());
    };
    if from.blocks_w != into.blocks_w || from.blocks_h != into.blocks_h {
        return Err(DecodeError::InconsistentPicture);
    }
    let stride = from.blocks_w as usize;
    copy(rect, (4, 4), stride, &from.field, &mut into.field)?;
    copy(rect, (4, 4), stride, &from.ref_pocs, &mut into.ref_pocs)
}
