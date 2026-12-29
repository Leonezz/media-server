//! H.266 V4 §§7.4.3.8 and 7.4.8. An override of a disabled PPS
//! infers an enabled filter, with no disabled bit in the PH or SH.
//! The pinned oxideav-h266 decoder infers the opposite, omits the offsets and
//! unconditionally disables the filter if the PPS disabled it.
//! It also leaves PH chroma offsets at zero when they should inherit
//! the signalled luma offsets. The PPS inheritance path handles both.
use super::{DecodeError, MAX_LUMA_SAMPLES, VvcChromaFormat, VvcConfig};
use crate::{
    access::{CodedPicture, VvcSliceHeader, VvcSliceType},
    output::VvcOutputBatch,
};

pub(super) type Offsets = [i32; 6];

/// None denotes a disabled filter. Only a signalled override takes
/// precedence. The missing disabled bit on that path infers false.
pub(super) fn effective<T>(au: &CodedPicture<'_, T>, slice: &VvcSliceHeader) -> Option<Offsets> {
    let ph = au.picture_header();
    let pps = au.config().picture();
    let sh = &slice.controls;
    let (disabled, [y_b, y_t, cb_b, cb_t, cr_b, cr_t]) =
        if sh.sh_deblocking_params_present_flag == Some(true) {
            (
                sh.sh_deblocking_filter_disabled_flag,
                [
                    sh.sh_luma_beta_offset_div2,
                    sh.sh_luma_tc_offset_div2,
                    sh.sh_cb_beta_offset_div2,
                    sh.sh_cb_tc_offset_div2,
                    sh.sh_cr_beta_offset_div2,
                    sh.sh_cr_tc_offset_div2,
                ],
            )
        } else if ph.ph_deblocking_params_present_flag == Some(true) {
            (
                ph.ph_deblocking_filter_disabled_flag,
                [
                    ph.ph_luma_beta_offset_div2,
                    ph.ph_luma_tc_offset_div2,
                    ph.ph_cb_beta_offset_div2,
                    ph.ph_cb_tc_offset_div2,
                    ph.ph_cr_beta_offset_div2,
                    ph.ph_cr_tc_offset_div2,
                ],
            )
        } else {
            (
                pps.pps_deblocking_filter_disabled_flag,
                [
                    pps.pps_luma_beta_offset_div2,
                    pps.pps_luma_tc_offset_div2,
                    pps.pps_cb_beta_offset_div2,
                    pps.pps_cb_tc_offset_div2,
                    pps.pps_cr_beta_offset_div2,
                    pps.pps_cr_tc_offset_div2,
                ],
            )
        };
    let (beta, tc) = (y_b.unwrap_or(0), y_t.unwrap_or(0));
    (disabled != Some(true)).then_some([
        beta,
        tc,
        cb_b.unwrap_or(beta),
        cb_t.unwrap_or(tc),
        cr_b.unwrap_or(beta),
        cr_t.unwrap_or(tc),
    ])
}

#[cfg(feature = "decode")]
pub(super) fn enabled<T>(au: &CodedPicture<'_, T>, slice: &VvcSliceHeader) -> bool {
    effective(au, slice).is_some()
}

#[cfg(feature = "decode")]
pub(super) fn replacement<T>(
    au: &CodedPicture<'_, T>,
    current: Option<&VvcSliceHeader>,
) -> Option<Offsets> {
    let pps = au.config().picture();
    pps.dbf_suffix_bits?;
    // Enable the temporary PPS whenever any slice overrides it.
    // Each SH consumes its own coded offset widths.
    let values = match current {
        Some(slice) => effective(au, slice)?,
        None => au.slices().iter().find_map(|s| effective(au, s))?,
    };
    let inferred_chroma = au.picture_header().dbf_suffix_bits.is_some() && values[..2] != [0, 0];
    (pps.pps_deblocking_filter_disabled_flag == Some(true) || inferred_chroma).then_some(values)
}

// CtuWalker::continue_slice uses a single picture-wide filter pass.
// All slices share the PPS and PH. Values routed through either one
// are already common, so only compare the effective SH overrides.
// LMCS can genuinely vary per slice and is deliberately excluded.
fn same_alf(a: &VvcSliceHeader, b: &VvcSliceHeader) -> bool {
    a.sh_alf_enabled_flag == b.sh_alf_enabled_flag
        && a.sh_alf_aps_id_luma == b.sh_alf_aps_id_luma
        && a.sh_alf_cb_enabled_flag == b.sh_alf_cb_enabled_flag
        && a.sh_alf_cr_enabled_flag == b.sh_alf_cr_enabled_flag
        && a.sh_alf_aps_id_chroma == b.sh_alf_aps_id_chroma
        && a.sh_alf_cc_cb_aps_id == b.sh_alf_cc_cb_aps_id
        && a.sh_alf_cc_cr_aps_id == b.sh_alf_cc_cr_aps_id
}

// §7.4.8. Each column starts a fresh walker with the
// common APS and its own sh_explicit_scaling_list_used_flag.
fn same_picture_tools(a: &VvcSliceHeader, b: &VvcSliceHeader, local_aps: bool) -> bool {
    let (x, y) = (&a.controls, &b.controls);
    (local_aps || a.sh_explicit_scaling_list_used_flag == b.sh_explicit_scaling_list_used_flag)
        && x.sh_cb_qp_offset.unwrap_or(0) == y.sh_cb_qp_offset.unwrap_or(0)
        && x.sh_cr_qp_offset.unwrap_or(0) == y.sh_cr_qp_offset.unwrap_or(0)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FilterPlan {
    Picture,
    Separate,
    // Full-height independent columns without a DBF window. The
    // inverse map can precede picture-wide SAO and ALF passes.
    DirectColumns,
    Strips,
    Columns(ColumnLimits),
}

impl FilterPlan {
    pub(super) fn intra_columns(self) -> bool {
        matches!(
            self,
            Self::Columns(ColumnLimits::Intra { .. }) | Self::DirectColumns
        )
    }

    // Only these pure I columns can bind the inverse map before
    // committing a region. A window then deblocks the assembled luma.
    pub(super) fn local_aps<S>(self, au: &CodedPicture<'_, S>) -> bool {
        self == Self::DirectColumns
            || (self.intra_columns() && au.slices().iter().any(|s| super::slice_lmcs(au, s)))
    }

    pub(super) fn separate(self) -> bool {
        matches!(
            self,
            Self::Separate | Self::DirectColumns | Self::Strips | Self::Columns(_)
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ColumnLimits {
    // Y, C and any preserved ISP views share a single allocation.
    Intra {
        capacity: usize,
        luma: usize,
        chroma: usize,
        isp: usize,
    },
    // Inter needs motion. Larger minimum blocks keep their raw records.
    Projected {
        raw: usize,
        projected: usize,
        motion: bool,
    },
}

impl ColumnLimits {
    // Each record pays for this many 4x4 cells including the masks.
    // The deblocking implementation checks the byte costs at build time.
    pub(super) const INTER_CELLS: usize = 4;
    pub(super) const INTRA_CELLS: usize = 10;
}

#[derive(Clone, Copy)]
enum ColumnCoding {
    Intra { dual: bool, isp: bool },
    Inter,
}

// §8.8.1. Independent regions may require a separate full-size
// filter surface, including multiple tiles in a single slice. Closing
// only the tile boundaries does not isolate strips of the same tile.
pub(super) fn independent<T>(au: &CodedPicture<'_, T>) -> bool {
    let pps = au.config().picture();
    let Some(grid) = &pps.grid else {
        return false;
    };
    grid.rectangular_slices().len() == au.slices().len()
        && ((au.slices().len() > 1
            && grid.pps_loop_filter_across_slices_enabled_flag == Some(false))
            || (pps.tile_count() > 1
                && grid.pps_loop_filter_across_tiles_enabled_flag == Some(false)
                && grid
                    .pps_exp_slice_height_in_ctus_minus1
                    .iter()
                    .all(Vec::is_empty)))
}

// The picture-wide postpass retains one record per coded leaf.
pub(super) const MAX_CUS: usize = 1 << 16;

pub(super) fn within_cu_limit(config: &VvcConfig) -> bool {
    fits_projection(
        config.reference_geometry().coded_size(),
        config.sequence().prefix.sps_chroma_format_idc,
        4,
        false,
    )
}

// §§6.3, 6.4.1–3, 7.3.11.4 and 7.4.12.4. A single-tree or luma
// leaf covers at least one 4x4 cell. In a local dual tree the
// additional chroma leaf covers the parent of a split, at least
// two cells. That mode transition cannot recur below the parent.
// In a global 4:2:0 chroma tree QT requires chroma size > 4,
// BT area > 16 and TT area > 32. Each leaf covers at least 16
// chroma samples, i.e. four luma cells. Both coded dimensions are
// multiples of 8 (§7.4.3.5), including at partial CTUs. Count
// the coded picture before conformance cropping.
//
// For the WPP subset reader we also have the active MinCbSizeY
// (§§7.4.3.4, 7.4.3.8 and 7.4.8). It is the floor for both trees:
// MinQtSize is at least MinCbSizeY, BT needs > MinCbSizeY and
// TT needs > 2 * MinCbSizeY in the split dimension. Picture edges
// are aligned to that grid, including inferred boundary splits.
//
// With an 8x8 or larger floor no split can start a local dual
// tree. Every nonzero ModeTypeCondition (§7.4.12.4) would produce
// a child of area at most 32 or width 4. Only a global dual-tree
// I slice can then have a second leaf for a minimum cell.
fn fits_projection(
    (width, height): (u32, u32),
    format: VvcChromaFormat,
    min_cb: u32,
    dual_intra: bool,
) -> bool {
    leaf_bound((width, height), format, min_cb, dual_intra)
        .is_some_and(|(cells, extra)| cells + extra <= MAX_CUS as u64)
}

fn leaf_bound(
    (width, height): (u32, u32),
    format: VvcChromaFormat,
    min_cb: u32,
    dual_intra: bool,
) -> Option<(u64, u64)> {
    let cells = u64::from(width.div_ceil(min_cb)) * u64::from(height.div_ceil(min_cb));
    let chroma = match format {
        VvcChromaFormat::Monochrome => 0,
        VvcChromaFormat::Yuv420 if min_cb == 4 && dual_intra => cells.div_ceil(4),
        VvcChromaFormat::Yuv420 if min_cb == 4 => cells.div_ceil(2),
        VvcChromaFormat::Yuv420 if dual_intra => cells,
        VvcChromaFormat::Yuv420 => 0,
        VvcChromaFormat::Yuv422 | VvcChromaFormat::Yuv444 => return None,
    };
    Some((cells, chroma))
}

// §§7.3.11.3, 7.3.11.9 and 8.8.3.1. For full-height tile columns
// keep only adjacent columns. The directional exclusions cover CU
// edges. Global dual trees first divide 128x128 CTUs into 64x64
// quadrants. For smaller transform limits a tiled intra CU supplies
// one filter record per transform unit (§7.3.11.9).
pub(super) fn columns<S>(au: &CodedPicture<'_, S>) -> Option<FilterPlan> {
    let config = au.config();
    let kind = au.slices().first()?.slice_type();
    let sps = config.sequence();
    let ctu = 1 << (5 + sps.prefix.sps_log2_ctu_size_minus5);
    let dual = kind == VvcSliceType::I && sps.sps_qtbtt_dual_tree_intra_flag == Some(true);
    let (width, height) = config.reference_geometry().coded_size();
    let format = sps.prefix.sps_chroma_format_idc;
    let tiled = super::tiled_transforms(config);
    let isp = sps.sps_isp_enabled_flag;
    if (kind != VvcSliceType::I && sps.sps_sbt_enabled_flag)
        || (ctu > 64 && !dual && (kind != VvcSliceType::I || format != VvcChromaFormat::Yuv420))
        || ((tiled || isp) && (kind != VvcSliceType::I || format != VvcChromaFormat::Yuv420))
        || config.picture().tile_count() != width.div_ceil(ctu)
    {
        return None;
    }
    let min_cb = 1 << (2 + sps.sps_log2_min_luma_coding_block_size_minus2);
    let mapped_intra =
        kind == VvcSliceType::I && au.slices().iter().any(|s| super::slice_lmcs(au, s));
    let min_record = if mapped_intra {
        // Mapped columns need separate component views and the ISP
        // backup regardless of the original CU size. Charge the same
        // conservative four-sample grid for every MinCbSizeY.
        4
    } else if tiled {
        // An implicit 32x32 TU may be smaller than MinCbSizeY.
        min_cb.min(32)
    } else {
        min_cb
    };
    // native_tile_plan excludes IBC, palette and BDPCM and verifies
    // that all slices use this same type.
    let coding = if kind == VvcSliceType::I {
        ColumnCoding::Intra { dual, isp }
    } else {
        ColumnCoding::Inter
    };
    column_limits((2 * ctu, height), format, min_record, coding).map(FilterPlan::Columns)
}

fn column_limits(
    size: (u32, u32),
    format: VvcChromaFormat,
    min_cb: u32,
    coding: ColumnCoding,
) -> Option<ColumnLimits> {
    let (dual, isp, per_record) = match coding {
        ColumnCoding::Intra { dual, isp } => (dual, isp, ColumnLimits::INTRA_CELLS),
        ColumnCoding::Inter => (false, false, ColumnLimits::INTER_CELLS),
    };
    let (cells, extra) = leaf_bound(size, format, min_cb, dual)?;
    let raw = cells + extra;
    let motion = matches!(coding, ColumnCoding::Inter);
    // §§7.3.11.4, 7.4.12.4. In a 4:2:0 I slice every split into
    // a 4x4 CU (QT or TT at area 64, BT at 32) switches to the
    // luma tree or is already in it. Joint leaves and local chroma
    // leaves tile the same chroma plane without overlap. Each thus
    // covers at least two 4x4 cells, or four in a global chroma tree.
    // ISP keeps one chroma record and implicit 32-sample transforms
    // also respect these minima. The two component copies together
    // therefore fit the same upper bound as the raw records.
    let grid = u64::from(size.0.div_ceil(4)) * u64::from(size.1.div_ceil(4));
    let grids = grid.div_ceil(per_record as u64);
    let separate = !motion && format == VvcChromaFormat::Yuv420 && min_cb == 4;
    if separate {
        // §7.3.11.5, equations (53) and (55). An ISP CU must be
        // larger than the minimum 4x4 transform block. Each original
        // preserved between the two directions covers at least two
        // complete luma cells, even on a partial CTU boundary. Its
        // second view fits in the luma cell left free by the split.
        // The lookup-grid allowance also covers the u16 view indices.
        let splits = if isp { cells / 2 } else { 0 };
        let remaining = (MAX_CUS as u64).checked_sub(grids)?;
        // At CTU size 128 each rolling pair spans 256 samples. The
        // native joint-tree path cannot reconstruct an intra CU spanning
        // multiple 64x64 transforms. Admit sparse pictures by charging
        // the actual component groups, never exceeding the remaining
        // slots. Other layouts retain their worst-case admission test.
        const JOINT_PAIR_WIDTH: u32 = 2 * 128;
        if remaining == 0 || (raw > remaining && (dual || size.0 != JOINT_PAIR_WIDTH)) {
            return None;
        }
        return Some(ColumnLimits::Intra {
            capacity: raw.min(remaining) as usize,
            luma: cells as usize,
            chroma: extra as usize,
            isp: splits as usize,
        });
    }
    let projected = if extra == 0 && !isp { cells } else { 2 * cells };
    (raw + projected + grids <= MAX_CUS as u64).then_some(ColumnLimits::Projected {
        raw: raw as usize,
        projected: projected as usize,
        motion,
    })
}

// §§7.3.11.5 and 7.3.11.10. With palette, IBC, BDPCM and ACT off every
// intra luma or joint leaf needs two mode bins (MIP and transpose,
// MRL and index, or MPM and planar/remainder) and at least the first
// luma CBF, even for ISP. A chroma leaf needs its mode and both CBFs.
//
// §§7.3.11.5, 7.3.11.7 and 7.4.12.5. Inferred skip flags on 4x4
// and intra-only leaves still lead to the intra case. Every inter CU
// signals cu_skip_flag. A non-skip also signals general_merge_flag.
// On skip the second bin is mmvd_merge_flag or the first merge_idx
// bin, unless MMVD is off and (58) gives only one candidate.
// Joint 128 inter slices use actual records instead of this bound.
pub(super) fn fits_subsets(
    intra: bool,
    config: &VvcConfig,
    slices: impl Iterator<Item = (u32, u32)>,
) -> bool {
    const MAX_MERGE_CANDIDATES: u8 = 6;
    let sequence = config.sequence();
    if fits_projection(
        config.reference_geometry().coded_size(),
        sequence.prefix.sps_chroma_format_idc,
        1 << (sequence.sps_log2_min_luma_coding_block_size_minus2 + 2),
        intra && sequence.sps_qtbtt_dual_tree_intra_flag == Some(true),
    ) {
        return true;
    }
    let min_bins = if intra {
        3
    } else {
        let max_merge = MAX_MERGE_CANDIDATES - sequence.sps_six_minus_max_num_merge_cand;
        1 + u64::from(sequence.sps_mmvd_enabled_flag || max_merge > 1)
    };
    fits_bin_budget(min_bins, slices)
}

// §§9.3.2.5 and 9.3.4.3.2–5. Each subset starts with 9 bits and
// range 510. Every decision shrinks the range by at least 4 (1592).
// Each renormalization bit restores at most 255 and each bypass bin
// takes one bit. Before the final terminate bin the range is at least
// 256. Thus a B-bit subset can contain at most 64 * (B - 8) decision
// and bypass bins, including the initial credit of 510 - 256. Count
// all RBSP bits, including alignment and zero words, conservatively.
fn fits_bin_budget(min_bins: u64, slices: impl Iterator<Item = (u32, u32)>) -> bool {
    const MAX_BINS_PER_BIT: u64 = 64;
    let mut remaining = MAX_CUS as u64 * min_bins / MAX_BINS_PER_BIT;
    for (bits, subsets) in slices {
        let bits = u64::from(bits);
        let prefix = u64::from(subsets) * u64::from(u8::BITS);
        // A byte-aligned subset needs at least two bytes to initialize.
        if subsets == 0 || bits < 2 * prefix {
            return false;
        }
        let Some(left) = remaining.checked_sub(bits - prefix) else {
            return false;
        };
        remaining = left;
    }
    true
}

// The native dispatcher and the reconstruction walker use full
// coordinates even for a single region. Bound the sum of their
// picture-wide passes, independently of the peak allocation check.
pub(super) fn within_work_limit((width, height): (u32, u32), slices: usize) -> bool {
    let pixels = u64::from(width) * u64::from(height);
    slices > 0 && pixels <= MAX_LUMA_SAMPLES / slices as u64
}

// Direct intra windows already charge every possible ISP backup
// against the same two-column storage limit as unsplit leaves.
// Still cap the full-coordinate walker passes independently of storage.
// One pass per CTU-128 column at UHD costs at most 248,832,000 luma
// sample visits across the picture. Taller narrow pictures continue
// to use the general work limit above.
pub(super) fn within_intra_column_work_limit(
    plan: FilterPlan,
    (width, height): (u32, u32),
    columns: usize,
) -> bool {
    const MAX_WIDTH: u32 = 3840;
    const MAX_HEIGHT: u32 = 2160;
    const MAX_PASSES: usize = 30;
    plan.intra_columns()
        && (1..=MAX_WIDTH).contains(&width)
        && (1..=MAX_HEIGHT).contains(&height)
        && (2..=MAX_PASSES).contains(&columns)
}

// §§6.5.1, 8.8.3, 8.8.4. A single tile can be split into
// full-width CTU strips. Each strip has its own entropy context, but
// vertical deblocking must precede the Q-side horizontal seam and SAO
// classification must see the fully deblocked picture.
fn supports_strips<S, T>(au: &CodedPicture<'_, S>, batch: &VvcOutputBatch<T>) -> bool {
    let cfg = au.config();
    let seq = cfg.sequence();
    let Some(grid) = &cfg.picture().grid else {
        return false;
    };
    let slices = au.slices();
    let kind = slices[0].slice_type();
    let ctu = 1 << (5 + seq.prefix.sps_log2_ctu_size_minus5);
    let (width, height) = cfg.reference_geometry().coded_size();
    if cfg.picture().tile_count() != 1
        || !super::native_row_tools(cfg)
        || !super::supports_local_filters(au)
        || super::tiled_transforms(cfg)
        || ctu > 64
        || seq.sps_act_enabled_flag == Some(true)
        || !matches!(
            seq.prefix.sps_chroma_format_idc,
            VvcChromaFormat::Monochrome | VvcChromaFormat::Yuv420
        )
        || (kind != VvcSliceType::I
            && (!super::native_motion_tools(au) || !super::bdof_and_dmvr_disabled(au)))
        || grid.rectangular_slices().len() != slices.len()
    {
        return false;
    }
    let mut top = 0;
    for (i, ((sh, rect), refs)) in slices
        .iter()
        .zip(grid.rectangular_slices())
        .zip(&batch.references)
        .enumerate()
    {
        if sh.picture_address() != i as u32
            || rect.top_in_ctus != top
            || sh.slice_type() != kind
            || super::slice_lmcs(au, sh)
            || sh.collocated_reference(au.picture_header()).is_some()
            || refs.collocated.is_some()
        {
            return false;
        }
        top += rect.height_in_ctus;
        for (list, count) in refs.lists.iter().zip(sh.active_counts()) {
            let Ok(active) = super::active_bindings(list, count) else {
                return false;
            };
            if active.iter().any(|entry| {
                !matches!(
                    entry.source,
                    crate::output::VvcReferenceSource::Picture { .. }
                ) || entry.scale.is_none_or(|s| s.constraints_active)
                    || super::same_layer_poc(au.config(), batch.poc, entry).is_err()
            }) {
                return false;
            }
        }
    }
    // At most one record per component per 4×4 cell plus the
    // directional luma view. P-side records occupy the preceding strip.
    top == height.div_ceil(ctu)
        && u64::from(width.div_ceil(4)) * u64::from(height.div_ceil(4)) <= MAX_CUS as u64 / 3
}

// §§6.5.1, 7.4.3.6, 8.8.3–5. In the full-picture traversal the
// walker owns each CTB's slice and its ALF choices, including WPP
// restarts. With multiple subpictures keep one rectangle per region.
// Select by SPS so disabling ALF in every SH of an intervening picture
// does not change how its slice-local SAO and DBF settings are resolved.
pub(super) fn native_slice_filters<S>(au: &CodedPicture<'_, S>) -> bool {
    let config = au.config();
    let count = au.slices().len();
    if count < 2 || !config.is_independent_layer() {
        return false;
    }
    match &config.sequence().subpictures {
        Some(layout) if layout.regions.len() > 1 => {
            layout.regions.len() == count
                && config
                    .picture()
                    .grid
                    .as_ref()
                    .is_some_and(|grid| grid.rectangular_slices().len() == count)
        }
        _ => config.sequence().sps_alf_enabled_flag,
    }
}

pub(super) fn plan<S, T>(
    au: &CodedPicture<'_, S>,
    batch: &VvcOutputBatch<T>,
    tiles: Option<FilterPlan>,
    slice_regions: bool,
    sampling: &super::Sampling,
) -> Result<FilterPlan, DecodeError> {
    if au.slices().len() < 2 {
        return Ok(FilterPlan::Picture);
    }
    let first = &au.slices()[0];
    let common = effective(au, first);
    let local_aps = tiles.is_some_and(|plan| plan.local_aps(au));
    // §§7.3.11.2–3, 8.8.4–5. Each projected tile or strip starts
    // its own CABAC grid. Disabled SAO components stay NotApplied even
    // when edges can read samples from the neighbouring slice. Resolve
    // ALF choices in picture coordinates using the owning slice's APSs.
    let alf = au.slices().iter().any(|slice| super::slice_alf(au, slice));
    let resampled = slice_regions && sampling.resamples() && tiles == Some(FilterPlan::Separate);
    let projected = au.config().is_independent_layer()
        && ((tiles.is_some() && !slice_regions && sampling.unshifted()) || (resampled && alf));
    let by_id = native_slice_filters(au) && (tiles.is_none() || projected);
    let mut reason = None;
    for slice in &au.slices()[1..] {
        if (!by_id && !same_alf(first, slice)) || !same_picture_tools(first, slice, local_aps) {
            return Err(DecodeError::Unsupported("per-slice loop-filter parameters"));
        }
        let (x, y) = (&first.controls, &slice.controls);
        if common != effective(au, slice) {
            reason = Some("per-slice deblocking overrides");
        } else if !projected
            && (x.sh_sao_luma_used_flag != y.sh_sao_luma_used_flag
                || x.sh_sao_chroma_used_flag != y.sh_sao_chroma_used_flag)
        {
            reason.get_or_insert("per-slice loop-filter parameters");
        }
    }
    if batch.references.len() != au.slices().len() {
        return Err(DecodeError::InconsistentPicture);
    }
    // §§8.5.2.12 and 8.8.3.5, Note 1. The bounded RPR pass
    // resolves the temporal field and any deblocking grid against
    // each slice's own lists before the next walker opens. SAO uses
    // reconstructed samples, independent of the reference lists.
    if reason.is_none() && resampled && !independent(au) {
        return Ok(FilterPlan::Separate);
    }
    // The walker resolves each CTU's motion against its producing slice
    // for both boundary strength and collocated motion export.
    let Some(reason) = reason else {
        return Ok(FilterPlan::Picture);
    };
    if by_id && tiles.is_none() {
        return Ok(FilterPlan::Picture);
    }
    if alf || super::multiple_subpictures(au.config()) {
        return Err(DecodeError::Unsupported(reason));
    }
    if !within_work_limit(
        au.config().reference_geometry().coded_size(),
        au.slices().len(),
    ) {
        return Err(DecodeError::Limit);
    }
    if independent(au) {
        Ok(FilterPlan::Separate)
    } else if supports_strips(au, batch) {
        Ok(FilterPlan::Strips)
    } else {
        Err(DecodeError::Unsupported(reason))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adjacent_columns_charge_raw_records_component_copies_and_grids_together() {
        use ColumnCoding::{Inter, Intra};
        use VvcChromaFormat::*;
        // 17,472 cells, up to 8,736 local chroma leaves, two 17,472
        // component copies and 4,368 grid units use 65,520 slots.
        let fit = column_limits((128, 2184), Yuv420, 4, Inter).unwrap();
        assert_eq!(
            fit,
            ColumnLimits::Projected {
                raw: 26_208,
                projected: 34_944,
                motion: true
            }
        );
        assert!(column_limits((128, 2192), Yuv420, 4, Inter).is_none());
        let mono = column_limits((128, 2192), Monochrome, 4, Inter).unwrap();
        assert_eq!(
            mono,
            ColumnLimits::Projected {
                raw: 17_536,
                projected: 17_536,
                motion: true
            }
        );
        assert!(column_limits((128, 8200), Yuv420, 8, Inter).is_some());
        for format in [Yuv422, Yuv444] {
            assert!(column_limits((128, 800), format, 4, Inter).is_none());
        }
        assert!(column_limits((u32::MAX, u32::MAX), Yuv420, 4, Inter).is_none());
        assert!(!within_work_limit((3840, 2160), 30));

        // Direct component storage still needs both lookup grids and
        // the row/column masks. At height 5,120 this uses all 65,536 slots.
        let joint = Intra {
            dual: false,
            isp: false,
        };
        let fit = column_limits((128, 5120), Yuv420, 4, joint).unwrap();
        assert_eq!(
            fit,
            ColumnLimits::Intra {
                capacity: 61_440,
                luma: 40_960,
                chroma: 20_480,
                isp: 0
            }
        );
        assert!(column_limits((128, 5128), Yuv420, 4, joint).is_none());
        let dual = Intra {
            dual: true,
            isp: false,
        };
        let fit = column_limits((256, 3032), Yuv420, 4, dual).unwrap();
        assert_eq!(
            fit,
            ColumnLimits::Intra {
                capacity: 60_640,
                luma: 48_512,
                chroma: 12_128,
                isp: 0
            }
        );
        assert!(column_limits((256, 3040), Yuv420, 4, dual).is_none());
        assert!(column_limits((128, 7440), Yuv420, 8, dual).is_some());
        assert!(column_limits((128, 7448), Yuv420, 8, dual).is_none());
        let isp = Intra {
            dual: false,
            isp: true,
        };
        // At the 65,536-record limit every second luma slot can hold
        // an original ISP CU instead of a separate 4x4 leaf.
        let fit = column_limits((128, 5120), Yuv420, 4, isp).unwrap();
        assert_eq!(
            fit,
            ColumnLimits::Intra {
                capacity: 61_440,
                luma: 40_960,
                chroma: 20_480,
                isp: 20_480
            }
        );
        assert!(column_limits((128, 5128), Yuv420, 4, isp).is_none());
        assert_eq!(column_limits((256, 2560), Yuv420, 4, isp), Some(fit));
        // A taller joint picture reserves 4,109 slots for the
        // grids first. Only 61,427 of the 61,632 possible component
        // records including ISP originals may coexist.
        assert_eq!(
            column_limits((256, 2568), Yuv420, 4, isp),
            Some(ColumnLimits::Intra {
                capacity: 61_427,
                luma: 41_088,
                chroma: 20_544,
                isp: 20_544,
            })
        );
        assert!(column_limits((256, 40_960), Yuv420, 4, isp).is_none());
        assert!(column_limits((256, u32::MAX), Yuv420, 4, isp).is_none());
        let dual_isp = Intra {
            dual: true,
            isp: true,
        };
        let fit = column_limits((256, 2160), Yuv420, 4, dual_isp).unwrap();
        assert_eq!(
            fit,
            ColumnLimits::Intra {
                capacity: 43_200,
                luma: 34_560,
                chroma: 8_640,
                isp: 17_280
            }
        );
        assert!(within_intra_column_work_limit(
            FilterPlan::Columns(fit),
            (3840, 2160),
            30
        ));
        assert!(column_limits((256, 3032), Yuv420, 4, dual_isp).is_some());
        assert!(column_limits((256, 3040), Yuv420, 4, dual_isp).is_none());
        assert!(column_limits((128, 9632), Yuv420, 8, isp).is_some());
        assert!(column_limits((128, 9640), Yuv420, 8, isp).is_none());
    }

    #[test]
    fn independent_trees_and_partial_cells_share_the_projection_limit() {
        // 43,648 luma cells plus up to 21,824 local chroma leaves.
        use VvcChromaFormat::*;
        assert!(fits_projection((512, 1364), Yuv420, 4, false));
        assert!(!fits_projection((512, 1365), Yuv420, 4, false));
        // 52,428 luma cells plus at most 13,107 global chroma leaves.
        assert!(fits_projection((408, 2056), Yuv420, 4, true));
        assert!(!fits_projection((408, 2064), Yuv420, 4, true));
        assert!(!fits_projection((408, 2056), Yuv420, 4, false));
        assert!(!fits_projection((u32::MAX, u32::MAX), Yuv420, 4, false));
        assert!(fits_projection((512, 2048), Monochrome, 4, false));
        assert!(!fits_projection((512, 2049), Monochrome, 4, false));
        for format in [Yuv422, Yuv444] {
            assert!(!fits_projection((64, 64), format, 4, false));
        }
    }

    #[test]
    fn larger_minimum_blocks_bound_both_trees_at_partial_ctus() {
        use VvcChromaFormat::*;
        for side in [8, 16, 32, 64] {
            let width = 64 * side;
            let height = 512 * side;
            assert!(fits_projection((width, height), Yuv420, side, true));
            assert!(!fits_projection((width, height + side), Yuv420, side, true));
            assert!(fits_projection((width, 2 * height), Yuv420, side, false));
            assert!(!fits_projection(
                (width, 2 * height + side),
                Yuv420,
                side,
                false
            ));
            assert!(fits_projection(
                (width, 2 * height),
                Monochrome,
                side,
                false
            ));
            assert!(!fits_projection(
                (width, 2 * height + side),
                Monochrome,
                side,
                false
            ));
            assert!(!fits_projection((u32::MAX, u32::MAX), Yuv420, side, true));
            for format in [Yuv422, Yuv444] {
                assert!(!fits_projection((width, height), format, side, true));
            }
        }
        assert!(fits_projection((1920, 1080), Yuv420, 8, true));
    }

    #[test]
    fn sparse_budgets_include_every_arithmetic_restart() {
        // Two-byte subsets may spend up to 512 bins each.
        for (minimum, count) in [(1, 128), (2, 256), (3, 384)] {
            let fits = |n| fits_bin_budget(minimum, [(n * 16, n)].into_iter());
            assert!(fits(count));
            assert!(!fits(count + 1));
        }
        let fits = |bits, subsets| fits_bin_budget(3, [(bits, subsets)].into_iter());
        assert!(fits_bin_budget(3, [(192 * 16, 192); 2].into_iter()));
        assert!(!fits_bin_budget(
            3,
            [(192 * 16, 192), (192 * 16 + 8, 192)].into_iter()
        ));
        assert!(!fits(16, 0));
        assert!(!fits(16, 2));
        assert!(!fits(u32::MAX, u32::MAX));
        assert!(!fits(u32::MAX, 1));
    }

    #[test]
    fn direct_intra_columns_have_a_separate_uhd_work_limit() {
        let uhd = (3840, 2160);
        let plan = FilterPlan::Columns(ColumnLimits::Intra {
            capacity: 43_200,
            luma: 34_560,
            chroma: 8_640,
            isp: 0,
        });
        assert!(within_intra_column_work_limit(plan, uhd, 30));
        assert!(within_intra_column_work_limit(
            FilterPlan::DirectColumns,
            uhd,
            30
        ));
        for other in [
            FilterPlan::Separate,
            FilterPlan::Picture,
            FilterPlan::Columns(ColumnLimits::Projected {
                raw: 1,
                projected: 1,
                motion: false,
            }),
            FilterPlan::Columns(ColumnLimits::Projected {
                raw: 1,
                projected: 1,
                motion: true,
            }),
        ] {
            assert!(!within_intra_column_work_limit(other, uhd, 30));
        }
        assert!(!within_work_limit(uhd, 30));
        for (size, passes) in [
            ((3848, 2160), 30),
            ((3840, 2168), 30),
            (uhd, 31),
            (uhd, 1),
            (uhd, 0),
            ((0, 2160), 2),
            ((3840, 0), 2),
            ((u32::MAX, u32::MAX), usize::MAX),
        ] {
            assert!(!within_intra_column_work_limit(plan, size, passes));
            assert!(!within_intra_column_work_limit(
                FilterPlan::DirectColumns,
                size,
                passes
            ));
        }
    }

    #[test]
    fn repeated_passes_with_full_projection_share_one_work_limit() {
        let pair = (8192, 2048);
        assert!(within_work_limit(pair, 2));
        assert!(!within_work_limit(pair, 3));
        assert!(!within_work_limit((u32::MAX, u32::MAX), usize::MAX));
    }
}
