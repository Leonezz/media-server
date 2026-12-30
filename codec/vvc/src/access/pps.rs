//! PPS layout and picture/slice syntax switches (§§7.3.2.5 and 7.4.3.5).
use super::{VvcSequenceHeader, VvcSubpictureLayout, extension_bits, permitted, se_range, ue_max};
use crate::{
    VvcChromaFormat, VvcCodecError, VvcCodecResult, VvcPpsPrefix, VvcSpsPrefix,
    params::{bounded_bits, bounded_ue, conformance_offsets},
    syntax::trailing_bits,
};
use wire_codec::{
    BitCursor, ByteCursor, FieldSpec, RbspBitCursor, RbspByteCursor, StructSchema, WireInspectWith,
    WireSchema,
};

// Table A.2. Also cap the implementation at these values for unconstrained level 15.5.
pub(super) const MAX_TILES: u32 = 990;
pub(super) const MAX_TILE_COLS: u32 = 30;
pub(super) const MAX_SLICES: u32 = 1000;
// §A.4.2: maximum picture height is floor(sqrt(8 * MaxLumaPs)).
// Level 6.3 has MaxLumaPs = 80 216 064. At minimum CTU size (32),
// the largest possible number of tile-specific CTU rows is bounded.
const MAX_SUBSETS: u32 = MAX_TILE_COLS * 25_332_u32.div_ceil(32);

/// A rectangular slice in tile coordinates, with a CTU-row interval for
/// tiles split horizontally. All extents are positive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VvcRectangularSlice {
    pub first_tile: u32,
    pub width_in_tiles: u32,
    pub height_in_tiles: u32,
    pub top_in_ctus: u32,
    pub height_in_ctus: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "tile_grid", spec = media_standards::H266_V4, syntax = "7.3.2.5", semantics = "7.4.3.5")]
#[wire_transient(
    pps_num_exp_tile_columns_minus1,
    domain = Numeric,
    doc = "Explicit tile column count minus one."
)]
#[wire_transient(
    pps_num_exp_tile_rows_minus1,
    domain = Numeric,
    doc = "Explicit tile row count minus one."
)]
#[wire_transient(
    pps_num_exp_slices_in_tile,
    domain = Numeric,
    doc = "Number of explicitly signalled slice heights in one tile."
)]
#[wire_scope(column, doc = "Explicit tile column width.")]
#[wire_scope(row, doc = "Explicit tile row height.")]
#[wire_scope(slice, doc = "Explicit rectangular slice.")]
#[wire_scope(split, doc = "An explicit strip of CTUs inside one tile.")]
#[wire_scope(next_tile, doc = "Tile index change after a slice.")]
pub struct VvcTileGrid {
    /// Log2 coding tree unit size minus five, repeated from the SPS.
    #[wire(domain = Numeric)]
    pub pps_log2_ctu_size_minus5: u8,
    /// Explicit tile column widths in CTUs minus one.
    #[wire(domain = Numeric)]
    pub pps_tile_column_width_minus1: Vec<u32>,
    /// Explicit tile row heights in CTUs minus one.
    #[wire(domain = Numeric)]
    pub pps_tile_row_height_minus1: Vec<u32>,
    /// Enable cross-tile loop filtering.
    #[wire(domain = Flag)]
    pub pps_loop_filter_across_tiles_enabled_flag: Option<bool>,
    /// Rectangular slices instead of raster-scan tile runs.
    #[wire(domain = Flag)]
    pub pps_rect_slice_flag: Option<bool>,
    /// One rectangular slice per subpicture.
    #[wire(domain = Flag)]
    pub pps_single_slice_per_subpic_flag: Option<bool>,
    /// Rectangular slice count minus one when explicitly signalled.
    #[wire(domain = Numeric)]
    pub pps_num_slices_in_pic_minus1: Option<u32>,
    /// Explicit tile index deltas between slices.
    #[wire(domain = Flag)]
    pub pps_tile_idx_delta_present_flag: Option<bool>,
    /// Width in tiles of an explicitly sized rectangular slice minus one.
    #[wire(domain = Numeric)]
    pub pps_slice_width_in_tiles_minus1: Vec<Option<u32>>,
    /// Height in tiles of an explicitly sized rectangular slice minus one.
    #[wire(domain = Numeric)]
    pub pps_slice_height_in_tiles_minus1: Vec<Option<u32>>,
    /// Heights minus one for a single tile split into several slices.
    #[wire(domain = Numeric)]
    pub pps_exp_slice_height_in_ctus_minus1: Vec<Vec<u32>>,
    /// Explicit tile index differences in slice order.
    #[wire(domain = Numeric)]
    pub pps_tile_idx_delta_val: Vec<Option<i32>>,
    /// Allow filtering over slice boundaries.
    #[wire(domain = Flag)]
    pub pps_loop_filter_across_slices_enabled_flag: Option<bool>,
    #[wire(skip)]
    num_tiles: u32,
    #[wire(skip)]
    pub(super) row_heights: Vec<u32>,
    #[wire(skip)]
    pub(super) rectangles: Vec<VvcRectangularSlice>,
}

// §6.5.1 repeats the last explicit size, clipping the last run to the edge.
// Derive the count arithmetically, without expanding a potentially large grid.
fn axis(
    b: &mut impl BitCursor,
    scope: wire_codec::ScopeSpec,
    field: FieldSpec,
    count: u32,
    mut remaining: u32,
) -> VvcCodecResult<(Vec<u32>, u32)> {
    let mut values = Vec::new();
    let mut size = 0;
    for i in 0..count {
        if remaining == 0 {
            return Err(VvcCodecError::picture("tile dimensions exceed the picture"));
        }
        size = b.scope_indexed(scope, i, |b| ue_max(b, field, remaining - 1))? + 1;
        values.push(size - 1);
        remaining -= size;
    }
    let total = if size == 0 {
        1
    } else {
        count + remaining.div_ceil(size)
    };
    Ok((values, total))
}

// Expand only after the inferred count has been checked against Table A.2.
fn expand_axis(sizes_minus1: &[u32], count: u32, mut remaining: u32) -> Vec<u32> {
    let mut result = Vec::with_capacity(count as usize);
    let last = sizes_minus1.last().map_or(remaining, |v| v + 1);
    for i in 0..count {
        let size = sizes_minus1
            .get(i as usize)
            .map_or(last, |v| v + 1)
            .min(remaining);
        result.push(size);
        remaining -= size;
    }
    result
}

impl VvcTileGrid {
    /// Resolved rectangular slice addresses, including the final inferred
    /// slice and implicit strips in a split tile. Empty in raster-scan mode.
    pub fn rectangular_slices(&self) -> &[VvcRectangularSlice] {
        &self.rectangles
    }

    pub(super) fn columns(&self) -> u32 {
        self.num_tiles / self.row_heights.len() as u32
    }

    // §§6.3.1, 6.5.1. A subpicture contains complete tiles or a set of
    // complete CTU rows inside one tile. Explicit slices are consecutive
    // within a subpicture even when their tile addresses use signed deltas.
    fn bind_subpictures(
        &mut self,
        layout: &VvcSubpictureLayout,
        width: u32,
    ) -> VvcCodecResult<Vec<std::ops::Range<u32>>> {
        let nx = self.columns();
        let widths = expand_axis(&self.pps_tile_column_width_minus1, nx, width);
        let boundaries = |sizes: &[u32]| {
            let mut starts = Vec::with_capacity(sizes.len() + 1);
            starts.push(0);
            for size in sizes {
                starts.push(starts.last().unwrap() + size);
            }
            starts
        };
        let columns = boundaries(&widths);
        let rows = boundaries(&self.row_heights);
        let single = self.pps_single_slice_per_subpic_flag == Some(true);
        let mut ranges = Vec::with_capacity(layout.regions.len());
        let mut index = 0;
        for region in &layout.regions {
            let [l, t, r, b] = region.bounds();
            let col = |x| {
                columns
                    .binary_search(&x)
                    .map(|i| i as u32)
                    .map_err(|_| VvcCodecError::picture("subpicture cuts a tile column"))
            };
            let x = col(l)?;
            let right = col(r)?;
            let y = rows.partition_point(|&v| v <= t) - 1;
            let bottom = rows.partition_point(|&v| v < b);
            if bottom >= rows.len()
                || ((t != rows[y] || b != rows[bottom]) && (right != x + 1 || bottom != y + 1))
            {
                return Err(VvcCodecError::picture(
                    "subpicture spans part of multiple tiles",
                ));
            }
            let start = index;
            if single {
                self.rectangles.push(VvcRectangularSlice {
                    first_tile: y as u32 * nx + x,
                    width_in_tiles: right - x,
                    height_in_tiles: (bottom - y) as u32,
                    top_in_ctus: t,
                    height_in_ctus: b - t,
                });
                index += 1;
            } else {
                while let Some(slice) = self.rectangles.get(index as usize) {
                    let col = slice.first_tile % nx;
                    if col < x
                        || col + slice.width_in_tiles > right
                        || slice.top_in_ctus < t
                        || slice.top_in_ctus + slice.height_in_ctus > b
                    {
                        break;
                    }
                    index += 1;
                }
            }
            if index == start {
                return Err(VvcCodecError::picture("no matching slices for subpicture"));
            }
            ranges.push(start..index);
        }
        if index as usize != self.rectangles.len() {
            return Err(VvcCodecError::picture("slice crosses subpicture boundary"));
        }
        Ok(ranges)
    }

    // §§7.4.2.4.5, 7.4.8. An explicit delta can move back in raster order,
    // but every CTU still needs decoded neighbours on the left and above.
    fn ready(occupied: &[bool], tile: u32, columns: u32) -> bool {
        !occupied[tile as usize]
            && (tile.is_multiple_of(columns) || occupied[(tile - 1) as usize])
            && (tile < columns || occupied[(tile - columns) as usize])
    }

    /// §6.5.1, Eq. (21). The occupied map is per tile, not per CTU.
    fn rectangles(&mut self, b: &mut impl BitCursor) -> VvcCodecResult<()> {
        let f = &Self::F;
        let nx = self.columns();
        let ny = self.row_heights.len() as u32;
        let count = self.pps_num_slices_in_pic_minus1.unwrap_or(0) + 1;
        let delta = self.pps_tile_idx_delta_present_flag == Some(true);
        let mut occupied = vec![false; self.num_tiles as usize];
        let mut first = 0_u32;
        let mut previous_height = 1;
        let mut row_starts = Vec::with_capacity(ny as usize + 1);
        row_starts.push(0);
        for &h in &self.row_heights {
            row_starts.push(row_starts.last().unwrap() + h);
        }
        while self.rectangles.len() < count as usize {
            let i = self.rectangles.len();
            if first >= self.num_tiles || occupied[first as usize] {
                return Err(VvcCodecError::picture(
                    "invalid first tile for rectangular slice",
                ));
            }
            let x = first % nx;
            let y = first / nx;
            let row_height = self.row_heights[y as usize];
            let (w, h, strips) = if i + 1 == count as usize {
                (nx - x, ny - y, Vec::new())
            } else {
                b.scope_indexed(f.slice, i as u32, |b| {
                    let width = (x + 1 < nx)
                        .then(|| ue_max(b, f.pps_slice_width_in_tiles_minus1, nx - x - 1))
                        .transpose()?;
                    let height = (y + 1 < ny && (delta || x == 0))
                        .then(|| ue_max(b, f.pps_slice_height_in_tiles_minus1, ny - y - 1))
                        .transpose()?;
                    self.pps_slice_width_in_tiles_minus1[i] = width;
                    self.pps_slice_height_in_tiles_minus1[i] = height;
                    let w = width.unwrap_or(0) + 1;
                    let h = if y + 1 == ny {
                        1
                    } else {
                        height.map_or(previous_height, |v| v + 1)
                    };
                    let mut strips = Vec::new();
                    if w == 1 && h == 1 && row_height > 1 {
                        let left = count - i as u32;
                        let explicit =
                            ue_max(b, f.pps_num_exp_slices_in_tile, (row_height - 1).min(left))?;
                        if explicit > 0 {
                            let (sizes, total) = axis(
                                b,
                                f.split,
                                f.pps_exp_slice_height_in_ctus_minus1,
                                explicit,
                                row_height,
                            )?;
                            if total > left {
                                return Err(VvcCodecError::picture(
                                    "split tile exceeds declared slice count",
                                ));
                            }
                            strips = expand_axis(&sizes, total, row_height);
                            self.pps_exp_slice_height_in_ctus_minus1[i] = sizes;
                        }
                    }
                    Ok::<_, VvcCodecError>((w, h, strips))
                })?
            };
            if h > ny - y {
                return Err(VvcCodecError::picture("slice exceeds tile row bounds"));
            }
            for row in y..y + h {
                for col in x..x + w {
                    let tile = row * nx + col;
                    if !Self::ready(&occupied, tile, nx) {
                        return Err(VvcCodecError::picture(
                            "overlapping slice or unavailable tile neighbour",
                        ));
                    }
                    occupied[tile as usize] = true;
                }
            }
            let mut top = row_starts[y as usize];
            let rect = VvcRectangularSlice {
                first_tile: first,
                width_in_tiles: w,
                height_in_tiles: h,
                top_in_ctus: top,
                height_in_ctus: row_starts[(y + h) as usize] - top,
            };
            if strips.is_empty() {
                self.rectangles.push(rect);
            } else {
                for size in strips {
                    self.rectangles.push(VvcRectangularSlice {
                        top_in_ctus: top,
                        height_in_ctus: size,
                        ..rect
                    });
                    top += size;
                }
            }
            previous_height = h;
            let last = self.rectangles.len() - 1;
            if last + 1 == count as usize {
                break;
            }
            if delta {
                let field = f.pps_tile_idx_delta_val;
                let next = b.scope_indexed(f.next_tile, last as u32, |b| {
                    b.try_map_se(field, |v| {
                        let target = i64::from(first).checked_add(v);
                        if let Some(next) = target
                            && (0..i64::from(self.num_tiles)).contains(&next)
                            && Self::ready(&occupied, next as u32, nx)
                        {
                            Ok(next as u32)
                        } else {
                            Err(VvcCodecError::picture(
                                "invalid rectangular slice tile delta",
                            ))
                        }
                    })
                })?;
                self.pps_tile_idx_delta_val[last] = Some(next as i32 - first as i32);
                first = next;
            } else {
                first += w;
                if first.is_multiple_of(nx) {
                    first += (h - 1) * nx;
                }
            }
        }
        if occupied.contains(&false) {
            return Err(VvcCodecError::picture(
                "unassigned tile in rectangular slices",
            ));
        }
        Ok(())
    }

    fn decode(
        b: &mut impl RbspBitCursor,
        pps: &VvcPpsPrefix,
        sps: &VvcSpsPrefix,
        has_subpictures: bool,
    ) -> VvcCodecResult<Self> {
        let f = &Self::F;
        let log2 = bounded_bits(b, f.pps_log2_ctu_size_minus5, 2, 2)?;
        if log2 != sps.sps_log2_ctu_size_minus5 {
            return Err(b.field_error(
                f.pps_log2_ctu_size_minus5,
                VvcCodecError::picture("PPS/SPS CTU size mismatch"),
            ));
        }
        let ctu = 1 << (log2 + 5);
        let width = pps.pps_pic_width_in_luma_samples.div_ceil(ctu);
        let height = pps.pps_pic_height_in_luma_samples.div_ceil(ctu);
        let cols = ue_max(
            b,
            f.pps_num_exp_tile_columns_minus1,
            width.min(MAX_TILE_COLS) - 1,
        )? + 1;
        let rows = ue_max(b, f.pps_num_exp_tile_rows_minus1, height.min(MAX_TILES) - 1)? + 1;
        let (cw, nx) = axis(b, f.column, f.pps_tile_column_width_minus1, cols, width)?;
        let (rh, ny) = axis(b, f.row, f.pps_tile_row_height_minus1, rows, height)?;
        if nx > MAX_TILE_COLS || ny > MAX_TILES / nx {
            return Err(VvcCodecError::unsupported(
                "tile grid exceeds implementation limits",
            ));
        }
        let num_tiles = nx * ny;
        let tile_filter = (num_tiles > 1)
            .then(|| b.bit(f.pps_loop_filter_across_tiles_enabled_flag))
            .transpose()?;
        let rect = (num_tiles > 1)
            .then(|| {
                b.try_map_bit(f.pps_rect_slice_flag, |v| {
                    if !v && has_subpictures {
                        Err(VvcCodecError::invalid(f.pps_rect_slice_flag, v))
                    } else {
                        Ok(v)
                    }
                })
            })
            .transpose()?;
        let single = rect
            .unwrap_or(true)
            .then(|| b.bit(f.pps_single_slice_per_subpic_flag))
            .transpose()?;
        let count = (single == Some(false))
            .then(|| ue_max(b, f.pps_num_slices_in_pic_minus1, MAX_SLICES - 1))
            .transpose()?;
        let delta = (count.unwrap_or(0) > 1)
            .then(|| b.bit(f.pps_tile_idx_delta_present_flag))
            .transpose()?;
        let n = count.unwrap_or(0) as usize;
        let mut grid = Self {
            pps_log2_ctu_size_minus5: log2,
            pps_tile_column_width_minus1: cw,
            row_heights: expand_axis(&rh, ny, height),
            pps_tile_row_height_minus1: rh,
            pps_loop_filter_across_tiles_enabled_flag: tile_filter,
            pps_rect_slice_flag: rect,
            pps_single_slice_per_subpic_flag: single,
            pps_num_slices_in_pic_minus1: count,
            pps_tile_idx_delta_present_flag: delta,
            pps_slice_width_in_tiles_minus1: vec![None; n],
            pps_slice_height_in_tiles_minus1: vec![None; n],
            pps_exp_slice_height_in_ctus_minus1: vec![Vec::new(); n],
            pps_tile_idx_delta_val: vec![None; if delta == Some(true) { n } else { 0 }],
            pps_loop_filter_across_slices_enabled_flag: None,
            num_tiles,
            rectangles: Vec::new(),
        };
        if rect != Some(false) && !(has_subpictures && single == Some(true)) {
            grid.rectangles(b)?;
        }
        grid.pps_loop_filter_across_slices_enabled_flag =
            (rect == Some(false) || single == Some(true) || count.unwrap_or(0) > 0)
                .then(|| b.bit(f.pps_loop_filter_across_slices_enabled_flag))
                .transpose()?;
        Ok(grid)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "pps_conformance_window", spec = media_standards::H266_V4, syntax = "7.3.2.5", semantics = "7.4.3.5")]
pub struct VvcPpsWindow {
    /// Left crop in horizontal chroma units.
    #[wire(domain = Numeric)]
    pub pps_conf_win_left_offset: u32,
    /// Right crop in horizontal chroma units.
    #[wire(domain = Numeric)]
    pub pps_conf_win_right_offset: u32,
    /// Top crop in vertical chroma units.
    #[wire(domain = Numeric)]
    pub pps_conf_win_top_offset: u32,
    /// Bottom crop in vertical chroma units.
    #[wire(domain = Numeric)]
    pub pps_conf_win_bottom_offset: u32,
}

impl VvcPpsWindow {
    fn decode(
        b: &mut impl BitCursor,
        pps: &VvcPpsPrefix,
        chroma: VvcChromaFormat,
    ) -> VvcCodecResult<Self> {
        let f = &Self::F;
        let [left, right, top, bottom] = conformance_offsets(
            b,
            [
                f.pps_conf_win_left_offset,
                f.pps_conf_win_right_offset,
                f.pps_conf_win_top_offset,
                f.pps_conf_win_bottom_offset,
            ],
            chroma,
            pps.pps_pic_width_in_luma_samples,
            pps.pps_pic_height_in_luma_samples,
        )?;
        Ok(Self {
            pps_conf_win_left_offset: left,
            pps_conf_win_right_offset: right,
            pps_conf_win_top_offset: top,
            pps_conf_win_bottom_offset: bottom,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "pic_parameter_set_rbsp", spec = media_standards::H266_V4, syntax = "7.3.2.5", semantics = "7.4.3.5")]
#[wire_scope(rbsp, doc = "Picture parameter set RBSP.")]
#[wire_scope(reference_list, doc = "Default active reference count for one list.")]
#[wire_scope(mapping, doc = "One PPS subpicture ID.")]
#[wire_transient(pps_num_subpics_minus1, domain = Numeric, doc = "Number of subpicture IDs minus one.")]
#[wire_transient(
    pps_subpic_id_mapping_present_flag,
    domain = Flag,
    doc = "The PPS carries a subpicture ID mapping."
)]
#[wire_transient(
    pps_chroma_qp_offset_list_len_minus1,
    domain = Numeric,
    doc = "Chroma QP offset list size minus one."
)]
#[wire_scope(chroma_offset, doc = "Chroma QP offsets for one CU list index.")]
#[wire_opaque(pps_extension_data_flag, doc = "Reserved PPS extension bits.")]
#[wire_transient(
    pps_conformance_window_flag,
    domain = Flag,
    doc = "Conformance offsets are present for this picture size."
)]
#[wire_transient(
    pps_no_pic_partition_flag,
    domain = Flag,
    doc = "No explicit tile or slice partitioning."
)]
#[wire_transient(
    pps_joint_cbcr_qp_offset_present_flag,
    domain = Flag,
    doc = "The joint CbCr QP offset follows."
)]
pub struct VvcPictureParameters {
    #[wire(skip)]
    pub prefix: VvcPpsPrefix,
    #[wire(skip)]
    pub conformance_window: Option<VvcPpsWindow>,
    /// Signal explicit resampling window offsets.
    #[wire(domain = Flag)]
    pub pps_scaling_window_explicit_signalling_flag: bool,
    /// Left scaling-window offset in horizontal chroma units.
    #[wire(domain = Numeric)]
    pub pps_scaling_win_left_offset: Option<i64>,
    /// Right scaling-window offset in horizontal chroma units.
    #[wire(domain = Numeric)]
    pub pps_scaling_win_right_offset: Option<i64>,
    /// Top scaling-window offset in vertical chroma units.
    #[wire(domain = Numeric)]
    pub pps_scaling_win_top_offset: Option<i64>,
    /// Bottom scaling-window offset in vertical chroma units.
    #[wire(domain = Numeric)]
    pub pps_scaling_win_bottom_offset: Option<i64>,
    /// Picture output flag is signalled in PH.
    #[wire(domain = Flag)]
    pub pps_output_flag_present_flag: bool,
    /// Subpicture ID bit length minus one, repeated from the SPS.
    #[wire(domain = Numeric)]
    pub pps_subpic_id_len_minus1: Option<u8>,
    /// Subpicture IDs, in index order, if the SPS delegates the mapping.
    #[wire(domain = Contextual)]
    pub pps_subpic_id: Vec<u16>,
    #[wire(skip)]
    pub(super) subpicture_slices: Vec<std::ops::Range<u32>>,
    #[wire(skip)]
    pub grid: Option<VvcTileGrid>,
    /// Include the CABAC initialization flag in P and B slice headers.
    #[wire(domain = Flag)]
    pub pps_cabac_init_present_flag: bool,
    /// Default active references minus one in L0 and L1.
    #[wire(domain = Numeric)]
    pub pps_num_ref_idx_default_active_minus1: [u8; 2],
    /// Allow explicit selection of the reference list 1 source and candidate index.
    #[wire(domain = Flag)]
    pub pps_rpl1_idx_present_flag: bool,
    /// Weighted prediction in P slices.
    #[wire(domain = Flag)]
    pub pps_weighted_pred_flag: bool,
    /// Weighted prediction in B slices.
    #[wire(domain = Flag)]
    pub pps_weighted_bipred_flag: bool,
    /// Enable reference wraparound.
    #[wire(domain = Flag)]
    pub pps_ref_wraparound_enabled_flag: bool,
    /// Width minus horizontal wraparound offset in minimum coding blocks.
    #[wire(domain = Numeric)]
    pub pps_pic_width_minus_wraparound_offset: Option<u32>,
    /// Initial luma QP minus 26.
    #[wire(domain = Numeric)]
    pub pps_init_qp_minus26: i32,
    /// Enable CU QP deltas.
    #[wire(domain = Flag)]
    pub pps_cu_qp_delta_enabled_flag: bool,
    /// Chroma tool offsets are signalled.
    #[wire(domain = Flag)]
    pub pps_chroma_tool_offsets_present_flag: bool,
    /// Cb QP offset.
    #[wire(domain = Numeric)]
    pub pps_cb_qp_offset: Option<i32>,
    /// Cr QP offset.
    #[wire(domain = Numeric)]
    pub pps_cr_qp_offset: Option<i32>,
    /// Joint CbCr QP offset.
    #[wire(domain = Numeric)]
    pub pps_joint_cbcr_qp_offset_value: Option<i32>,
    /// Permit additional slice chroma QP offsets.
    #[wire(domain = Flag)]
    pub pps_slice_chroma_qp_offsets_present_flag: Option<bool>,
    /// Additional chroma QP offsets per CU.
    #[wire(domain = Flag)]
    pub pps_cu_chroma_qp_offset_list_enabled_flag: Option<bool>,
    /// Coding unit Cb quantization offsets.
    #[wire(domain = Numeric)]
    pub pps_cb_qp_offset_list: Vec<i8>,
    /// Coding unit Cr quantization offsets.
    #[wire(domain = Numeric)]
    pub pps_cr_qp_offset_list: Vec<i8>,
    /// Coding unit joint CbCr quantization offsets.
    #[wire(domain = Numeric)]
    pub pps_joint_cbcr_qp_offset_list: Vec<i8>,
    /// Deblocking filter control is signalled.
    #[wire(domain = Flag)]
    pub pps_deblocking_filter_control_present_flag: bool,
    /// Allow picture or slice overrides of filter settings.
    #[wire(domain = Flag)]
    pub pps_deblocking_filter_override_enabled_flag: Option<bool>,
    /// Disable the deblocking filter.
    #[wire(domain = Flag)]
    pub pps_deblocking_filter_disabled_flag: Option<bool>,
    /// Signal deblocking controls in the picture header when set or in slice headers when clear.
    #[wire(domain = Flag)]
    pub pps_dbf_info_in_ph_flag: Option<bool>,
    /// Logical suffix after the DBF switches when a later override
    /// can infer filter activation or chroma offsets.
    #[wire(skip)]
    pub(crate) dbf_suffix_bits: Option<std::num::NonZeroU32>,
    /// Luma beta offset divided by two.
    #[wire(domain = Numeric)]
    pub pps_luma_beta_offset_div2: Option<i32>,
    /// Luma tc offset divided by two.
    #[wire(domain = Numeric)]
    pub pps_luma_tc_offset_div2: Option<i32>,
    /// Cb beta offset divided by two.
    #[wire(domain = Numeric)]
    pub pps_cb_beta_offset_div2: Option<i32>,
    /// Cb tc offset divided by two.
    #[wire(domain = Numeric)]
    pub pps_cb_tc_offset_div2: Option<i32>,
    /// Cr beta offset divided by two.
    #[wire(domain = Numeric)]
    pub pps_cr_beta_offset_div2: Option<i32>,
    /// Cr tc offset divided by two.
    #[wire(domain = Numeric)]
    pub pps_cr_tc_offset_div2: Option<i32>,
    /// Signal reference picture lists in the picture header when set or in slice headers when clear.
    #[wire(domain = Flag)]
    pub pps_rpl_info_in_ph_flag: Option<bool>,
    /// Signal SAO information in the picture header when set or in slice headers when clear.
    #[wire(domain = Flag)]
    pub pps_sao_info_in_ph_flag: Option<bool>,
    /// Signal ALF information in the picture header when set or in slice headers when clear.
    #[wire(domain = Flag)]
    pub pps_alf_info_in_ph_flag: Option<bool>,
    /// Picture header carries weighted prediction tables.
    #[wire(domain = Flag)]
    pub pps_wp_info_in_ph_flag: Option<bool>,
    /// Signal the QP delta in the picture header when set or in slice headers when clear.
    #[wire(domain = Flag)]
    pub pps_qp_delta_info_in_ph_flag: Option<bool>,
    /// Picture header carries extension bytes.
    #[wire(domain = Flag)]
    pub pps_picture_header_extension_present_flag: bool,
    /// Slice header carries extension bytes.
    #[wire(domain = Flag)]
    pub pps_slice_header_extension_present_flag: bool,
    /// Additional PPS extension data may follow when set.
    #[wire(domain = Flag)]
    pub pps_extension_flag: bool,
    #[wire(skip)]
    pub extension_data_bits: u32,
}

fn scaling_axis(
    b: &mut impl BitCursor,
    fields: [FieldSpec; 2],
    samples: u32,
    unit: u32,
) -> VvcCodecResult<[i64; 2]> {
    let limit = i128::from(samples);
    let valid = |offset: i128| (-15 * limit..limit).contains(&(i128::from(unit) * offset));
    let mut offsets = [0; 2];
    for (i, field) in fields.into_iter().enumerate() {
        offsets[i] = b.try_map_se(field, |v| {
            if valid(i128::from(v)) && valid(i128::from(v) + i128::from(offsets[0])) {
                Ok(v)
            } else {
                Err(VvcCodecError::picture(field.descriptor().name))
            }
        })?;
    }
    Ok(offsets)
}

impl VvcPictureParameters {
    /// A PPS with explicit partition syntax can still describe a single tile.
    pub(crate) fn tile_count(&self) -> u32 {
        self.grid.as_ref().map_or(1, |grid| grid.num_tiles)
    }

    /// Number of consecutively addressed slices (rectangular mode) or tiles (raster mode).
    pub fn address_count(&self) -> u32 {
        match &self.grid {
            None => 1,
            Some(grid) if grid.pps_rect_slice_flag == Some(false) => grid.num_tiles,
            Some(grid) => grid.rectangles.len() as u32,
        }
    }

    pub(crate) fn slice_range(
        &self,
        layout: &VvcSubpictureLayout,
        id: u16,
    ) -> Option<(usize, std::ops::Range<u32>)> {
        let index = if layout.sps_subpic_id_mapping_explicitly_signalled_flag {
            let ids = if layout.pps_mapping() {
                &self.pps_subpic_id
            } else {
                &layout.sps_subpic_id
            };
            ids.iter().position(|&v| v == id)?
        } else {
            usize::from(id)
        };
        Some((index, self.subpicture_slices.get(index)?.clone()))
    }

    /// §7.4.8 Eq. (141). WPP contributes one subset per tile-specific
    /// CTU row, including the final clipped row of a tile or split slice.
    pub(super) fn entry_points(
        &self,
        sps: &VvcSpsPrefix,
        address: u32,
        tiles_minus1: u32,
    ) -> VvcCodecResult<u32> {
        let format = sps.sample_format.expect("bound SPS");
        if !format.sps_entry_point_offsets_present_flag {
            return Ok(0);
        }
        let wpp = format.sps_entropy_coding_sync_enabled_flag;
        let count = match &self.grid {
            None if wpp => self
                .prefix
                .pps_pic_height_in_luma_samples
                .div_ceil(1 << (sps.sps_log2_ctu_size_minus5 + 5)),
            None => 1,
            Some(grid) if self.raster_scan() => {
                let columns = grid.columns();
                let mut n = 0;
                for tile in address..=address + tiles_minus1 {
                    n = u32::saturating_add(
                        n,
                        if wpp {
                            grid.row_heights[(tile / columns) as usize]
                        } else {
                            1
                        },
                    );
                }
                n
            }
            Some(grid) => {
                let rect = grid.rectangles[address as usize];
                rect.width_in_tiles.saturating_mul(if wpp {
                    rect.height_in_ctus
                } else {
                    rect.height_in_tiles
                })
            }
        };
        if count > MAX_SUBSETS {
            return Err(VvcCodecError::unsupported(
                "slice exceeds the CTU-row subset limit",
            ));
        }
        Ok(count - 1)
    }

    pub fn raster_scan(&self) -> bool {
        self.grid
            .as_ref()
            .is_some_and(|g| g.pps_rect_slice_flag == Some(false))
    }

    pub(super) fn allows_embedded_ph(&self) -> bool {
        self.subpicture_slices.is_empty()
            && !self.raster_scan()
            && self.address_count() == 1
            && ![
                self.pps_rpl_info_in_ph_flag,
                self.pps_sao_info_in_ph_flag,
                self.pps_alf_info_in_ph_flag,
                self.pps_wp_info_in_ph_flag,
                self.pps_dbf_info_in_ph_flag,
                self.pps_qp_delta_info_in_ph_flag,
            ]
            .contains(&Some(true))
    }

    pub(super) fn read_window(
        b: &mut impl BitCursor,
        prefix: &VvcPpsPrefix,
        chroma: VvcChromaFormat,
        full_size: bool,
    ) -> VvcCodecResult<Option<VvcPpsWindow>> {
        let flag = Self::F.pps_conformance_window_flag;
        b.try_map_bit(flag, |present| {
            if present && full_size {
                return Err(VvcCodecError::invalid(flag, present));
            }
            Ok(present)
        })?
        .then(|| {
            b.scope(VvcPpsWindow::SCHEMA.root, |b| {
                VvcPpsWindow::decode(b, prefix, chroma)
            })
        })
        .transpose()
    }

    fn decode(b: &mut impl RbspByteCursor, sequence: &VvcSequenceHeader) -> VvcCodecResult<Self> {
        let sps = &sequence.prefix;
        let f = &Self::F;
        let prefix = b.scope(VvcPpsPrefix::SCHEMA.root, VvcPpsPrefix::decode)?;
        if prefix.pps_seq_parameter_set_id != sps.sps_seq_parameter_set_id {
            return Err(VvcCodecError::picture("PPS references a different SPS"));
        }
        if prefix.pps_mixed_nalu_types_in_pic_flag
            && sequence
                .subpictures
                .as_ref()
                .is_none_or(|v| v.regions.len() < 2)
        {
            let field = VvcPpsPrefix::F.pps_mixed_nalu_types_in_pic_flag;
            return Err(b.field_error(field, VvcCodecError::invalid(field, true)));
        }
        let format = sps
            .sample_format
            .ok_or_else(|| VvcCodecError::picture("incomplete SPS sample format"))?;
        let min_cb = 1 << (sequence.sps_log2_min_luma_coding_block_size_minus2 + 2);
        let ctu = 1 << (sps.sps_log2_ctu_size_minus5 + 5);
        let max_wrap =
            (prefix.pps_pic_width_in_luma_samples / min_cb).checked_sub(ctu / min_cb + 2);
        for (v, limit, field) in [
            (
                prefix.pps_pic_width_in_luma_samples,
                sps.sps_pic_width_max_in_luma_samples,
                VvcPpsPrefix::F.pps_pic_width_in_luma_samples,
            ),
            (
                prefix.pps_pic_height_in_luma_samples,
                sps.sps_pic_height_max_in_luma_samples,
                VvcPpsPrefix::F.pps_pic_height_in_luma_samples,
            ),
        ] {
            if !v.is_multiple_of(min_cb)
                || v > limit
                || (v != limit && sps.sps_res_change_in_clvs_allowed_flag != Some(true))
            {
                return Err(b.field_error(field, VvcCodecError::invalid(field, v)));
            }
        }
        if sequence.sps_ref_wraparound_enabled_flag && max_wrap.is_none() {
            let field = VvcPpsPrefix::F.pps_pic_width_in_luma_samples;
            return Err(b.field_error(
                field,
                VvcCodecError::invalid(field, prefix.pps_pic_width_in_luma_samples),
            ));
        }
        let conformance_window =
            Self::read_window(b, &prefix, sps.sps_chroma_format_idc, prefix.full_size(sps))?;
        let pps_scaling_window_explicit_signalling_flag = permitted(
            b,
            f.pps_scaling_window_explicit_signalling_flag,
            sps.sps_ref_pic_resampling_enabled_flag,
        )?;
        let (x, y) = sps.sps_chroma_format_idc.units();
        let [
            pps_scaling_win_left_offset,
            pps_scaling_win_right_offset,
            pps_scaling_win_top_offset,
            pps_scaling_win_bottom_offset,
        ] = if pps_scaling_window_explicit_signalling_flag {
            let [l, r] = scaling_axis(
                b,
                [
                    f.pps_scaling_win_left_offset,
                    f.pps_scaling_win_right_offset,
                ],
                prefix.pps_pic_width_in_luma_samples,
                x,
            )?;
            let [t, d] = scaling_axis(
                b,
                [
                    f.pps_scaling_win_top_offset,
                    f.pps_scaling_win_bottom_offset,
                ],
                prefix.pps_pic_height_in_luma_samples,
                y,
            )?;
            [Some(l), Some(r), Some(t), Some(d)]
        } else {
            [None; 4]
        };
        let pps_output_flag_present_flag = b.bit(f.pps_output_flag_present_flag)?;
        let layout = sequence.subpictures.as_ref();
        let count = layout.map_or(1, |v| v.regions.len() as u32);
        let partitions = !permitted(b, f.pps_no_pic_partition_flag, count == 1)?;
        let pps_mapping = b.try_map_bit(f.pps_subpic_id_mapping_present_flag, |v| {
            if v == layout.is_some_and(VvcSubpictureLayout::pps_mapping) {
                Ok(v)
            } else {
                Err(VvcCodecError::invalid(
                    f.pps_subpic_id_mapping_present_flag,
                    v,
                ))
            }
        })?;
        let (pps_subpic_id_len_minus1, pps_subpic_id) = if pps_mapping {
            let layout = layout.expect("PPS subpicture map requested by SPS");
            let mut repeated = |field, expected: u32| {
                b.try_map_ue(field, |v| {
                    if v == u64::from(expected) {
                        Ok(())
                    } else {
                        Err(VvcCodecError::invalid(field, v))
                    }
                })
            };
            if partitions {
                repeated(f.pps_num_subpics_minus1, count - 1)?;
            }
            let len = layout.sps_subpic_id_len_minus1;
            repeated(f.pps_subpic_id_len_minus1, u32::from(len))?;
            (
                Some(len),
                super::subpicture::read_ids(b, f.mapping, f.pps_subpic_id, count, len)?,
            )
        } else {
            (None, Vec::new())
        };
        let mut grid = partitions
            .then(|| {
                b.scope(VvcTileGrid::SCHEMA.root, |b| {
                    VvcTileGrid::decode(b, &prefix, sps, layout.is_some())
                })
            })
            .transpose()?;
        let subpicture_slices = match (layout, grid.as_mut()) {
            (Some(layout), Some(g)) => {
                let width = prefix
                    .pps_pic_width_in_luma_samples
                    .div_ceil(1 << (sps.sps_log2_ctu_size_minus5 + 5));
                g.bind_subpictures(layout, width)?
            }
            (Some(_), None) => std::iter::once(0..1).collect(),
            (None, _) => Vec::new(),
        };
        let pps_cabac_init_present_flag = b.bit(f.pps_cabac_init_present_flag)?;
        let mut refs = [0; 2];
        for (i, entry) in refs.iter_mut().enumerate() {
            *entry = b.scope_indexed(f.reference_list, i as u32, |b| {
                bounded_ue(b, f.pps_num_ref_idx_default_active_minus1, 14)
            })?;
        }
        let pps_rpl1_idx_present_flag = b.bit(f.pps_rpl1_idx_present_flag)?;
        let pps_weighted_pred_flag =
            permitted(b, f.pps_weighted_pred_flag, sequence.sps_weighted_pred_flag)?;
        let pps_weighted_bipred_flag = permitted(
            b,
            f.pps_weighted_bipred_flag,
            sequence.sps_weighted_bipred_flag,
        )?;
        let pps_ref_wraparound_enabled_flag = permitted(
            b,
            f.pps_ref_wraparound_enabled_flag,
            sequence.sps_ref_wraparound_enabled_flag && max_wrap.is_some(),
        )?;
        let pps_pic_width_minus_wraparound_offset = pps_ref_wraparound_enabled_flag
            .then(|| {
                ue_max(
                    b,
                    f.pps_pic_width_minus_wraparound_offset,
                    max_wrap.expect("wraparound width checked"),
                )
            })
            .transpose()?;
        let pps_init_qp_minus26 = se_range(
            b,
            f.pps_init_qp_minus26,
            -26 - 6 * i32::from(format.sps_bitdepth_minus8),
            37,
        )?;
        let pps_cu_qp_delta_enabled_flag = b.bit(f.pps_cu_qp_delta_enabled_flag)?;
        let chroma = permitted(
            b,
            f.pps_chroma_tool_offsets_present_flag,
            sps.sps_chroma_format_idc != crate::VvcChromaFormat::Monochrome,
        )?;
        let pps_cb_qp_offset = chroma
            .then(|| se_range(b, f.pps_cb_qp_offset, -12, 12))
            .transpose()?;
        let pps_cr_qp_offset = chroma
            .then(|| se_range(b, f.pps_cr_qp_offset, -12, 12))
            .transpose()?;
        let joint = chroma
            && permitted(
                b,
                f.pps_joint_cbcr_qp_offset_present_flag,
                sequence.sps_joint_cbcr_enabled_flag == Some(true),
            )?;
        let pps_joint_cbcr_qp_offset_value = joint
            .then(|| se_range(b, f.pps_joint_cbcr_qp_offset_value, -12, 12))
            .transpose()?;
        let pps_slice_chroma_qp_offsets_present_flag = chroma
            .then(|| b.bit(f.pps_slice_chroma_qp_offsets_present_flag))
            .transpose()?;
        let pps_cu_chroma_qp_offset_list_enabled_flag = chroma
            .then(|| b.bit(f.pps_cu_chroma_qp_offset_list_enabled_flag))
            .transpose()?;
        let mut pps_cb_qp_offset_list = Vec::new();
        let mut pps_cr_qp_offset_list = Vec::new();
        let mut pps_joint_cbcr_qp_offset_list = Vec::new();
        if pps_cu_chroma_qp_offset_list_enabled_flag == Some(true) {
            let last = ue_max(b, f.pps_chroma_qp_offset_list_len_minus1, 5)?;
            for i in 0..=last {
                b.scope_indexed(f.chroma_offset, i, |b| {
                    pps_cb_qp_offset_list
                        .push(se_range(b, f.pps_cb_qp_offset_list, -12, 12)? as i8);
                    pps_cr_qp_offset_list
                        .push(se_range(b, f.pps_cr_qp_offset_list, -12, 12)? as i8);
                    if joint {
                        pps_joint_cbcr_qp_offset_list.push(se_range(
                            b,
                            f.pps_joint_cbcr_qp_offset_list,
                            -12,
                            12,
                        )? as i8);
                    }
                    Ok::<_, VvcCodecError>(())
                })?;
            }
        }
        let dbf = b.bit(f.pps_deblocking_filter_control_present_flag)?;
        let override_enabled = dbf
            .then(|| b.bit(f.pps_deblocking_filter_override_enabled_flag))
            .transpose()?;
        let dbf_disabled = dbf
            .then(|| b.bit(f.pps_deblocking_filter_disabled_flag))
            .transpose()?;
        let pps_dbf_info_in_ph_flag = (partitions && override_enabled == Some(true))
            .then(|| b.bit(f.pps_dbf_info_in_ph_flag))
            .transpose()?;
        let dbf_suffix_bits = if (dbf_disabled == Some(true) && override_enabled == Some(true))
            || (pps_dbf_info_in_ph_flag == Some(true)
                && !chroma
                && sequence.prefix.sps_chroma_format_idc != crate::VvcChromaFormat::Monochrome)
        {
            std::num::NonZeroU32::new(b.remaining_rbsp_bits()?)
        } else {
            None
        };
        let mut offset = |field, present| {
            (dbf_disabled == Some(false) && present)
                .then(|| se_range(b, field, -12, 12))
                .transpose()
        };
        let pps_luma_beta_offset_div2 = offset(f.pps_luma_beta_offset_div2, true)?;
        let pps_luma_tc_offset_div2 = offset(f.pps_luma_tc_offset_div2, true)?;
        let pps_cb_beta_offset_div2 = offset(f.pps_cb_beta_offset_div2, chroma)?;
        let pps_cb_tc_offset_div2 = offset(f.pps_cb_tc_offset_div2, chroma)?;
        let pps_cr_beta_offset_div2 = offset(f.pps_cr_beta_offset_div2, chroma)?;
        let pps_cr_tc_offset_div2 = offset(f.pps_cr_tc_offset_div2, chroma)?;
        let mut in_ph = |field| partitions.then(|| b.bit(field)).transpose();
        let pps_rpl_info_in_ph_flag = in_ph(f.pps_rpl_info_in_ph_flag)?;
        let pps_sao_info_in_ph_flag = in_ph(f.pps_sao_info_in_ph_flag)?;
        let pps_alf_info_in_ph_flag = in_ph(f.pps_alf_info_in_ph_flag)?;
        let pps_wp_info_in_ph_flag = if (pps_weighted_pred_flag || pps_weighted_bipred_flag)
            && pps_rpl_info_in_ph_flag == Some(true)
        {
            in_ph(f.pps_wp_info_in_ph_flag)?
        } else {
            None
        };
        let pps_qp_delta_info_in_ph_flag = in_ph(f.pps_qp_delta_info_in_ph_flag)?;
        let pps_picture_header_extension_present_flag =
            b.bit(f.pps_picture_header_extension_present_flag)?;
        let pps_slice_header_extension_present_flag =
            b.bit(f.pps_slice_header_extension_present_flag)?;
        let pps_extension_flag = b.bit(f.pps_extension_flag)?;
        let extension_data_bits = if pps_extension_flag {
            extension_bits(b, f.pps_extension_data_flag)?
        } else {
            0
        };
        trailing_bits(b)?;
        Ok(Self {
            prefix,
            conformance_window,
            pps_scaling_window_explicit_signalling_flag,
            pps_scaling_win_left_offset,
            pps_scaling_win_right_offset,
            pps_scaling_win_top_offset,
            pps_scaling_win_bottom_offset,
            pps_output_flag_present_flag,
            pps_subpic_id_len_minus1,
            pps_subpic_id,
            subpicture_slices,
            grid,
            pps_cabac_init_present_flag,
            pps_num_ref_idx_default_active_minus1: refs,
            pps_rpl1_idx_present_flag,
            pps_weighted_pred_flag,
            pps_weighted_bipred_flag,
            pps_ref_wraparound_enabled_flag,
            pps_pic_width_minus_wraparound_offset,
            pps_init_qp_minus26,
            pps_cu_qp_delta_enabled_flag,
            pps_chroma_tool_offsets_present_flag: chroma,
            pps_cb_qp_offset,
            pps_cr_qp_offset,
            pps_joint_cbcr_qp_offset_value,
            pps_slice_chroma_qp_offsets_present_flag,
            pps_cu_chroma_qp_offset_list_enabled_flag,
            pps_cb_qp_offset_list,
            pps_cr_qp_offset_list,
            pps_joint_cbcr_qp_offset_list,
            pps_deblocking_filter_control_present_flag: dbf,
            pps_deblocking_filter_override_enabled_flag: override_enabled,
            pps_deblocking_filter_disabled_flag: dbf_disabled,
            pps_dbf_info_in_ph_flag,
            dbf_suffix_bits,
            pps_luma_beta_offset_div2,
            pps_luma_tc_offset_div2,
            pps_cb_beta_offset_div2,
            pps_cb_tc_offset_div2,
            pps_cr_beta_offset_div2,
            pps_cr_tc_offset_div2,
            pps_rpl_info_in_ph_flag,
            pps_sao_info_in_ph_flag,
            pps_alf_info_in_ph_flag,
            pps_wp_info_in_ph_flag,
            pps_qp_delta_info_in_ph_flag,
            pps_picture_header_extension_present_flag,
            pps_slice_header_extension_present_flag,
            pps_extension_flag,
            extension_data_bits,
        })
    }
}

impl WireInspectWith<&VvcSequenceHeader> for VvcPictureParameters {
    type Error = VvcCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(c: &mut C, sps: &VvcSequenceHeader) -> VvcCodecResult<Self> {
        c.rbsp_bits(Self::F.rbsp, c.remaining(), |b| Self::decode(b, sps))
    }
}
