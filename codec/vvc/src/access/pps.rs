//! PPS layout and picture/slice syntax switches (§§7.3.2.5 and 7.4.3.5).
use super::{disabled, se_range, ue_max};
use crate::{
    VvcCodecError, VvcCodecResult, VvcPpsPrefix, VvcSpsPrefix,
    params::{bounded_bits, bounded_ue, conformance_offsets},
    syntax::trailing_bits,
};
use wire_codec::{
    BitCursor, ByteCursor, FieldSpec, RbspBitCursor, StructSchema, WireInspectWith, WireSchema,
};

// Table A.2. Also cap the implementation at these values for unconstrained level 15.5.
const MAX_TILES: u32 = 990;
const MAX_TILE_COLS: u32 = 30;
const MAX_SLICES: u32 = 1000;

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
    pub pps_slice_width_in_tiles_minus1: Vec<u32>,
    /// Height in tiles of an explicitly sized rectangular slice minus one.
    #[wire(domain = Numeric)]
    pub pps_slice_height_in_tiles_minus1: Vec<u32>,
    /// Heights minus one for a single tile split into several slices.
    #[wire(domain = Numeric)]
    pub pps_exp_slice_height_in_ctus_minus1: Vec<u32>,
    /// Allow filtering over slice boundaries.
    #[wire(domain = Flag)]
    pub pps_loop_filter_across_slices_enabled_flag: Option<bool>,
    #[wire(skip)]
    num_tiles: u32,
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

impl VvcTileGrid {
    fn decode(
        b: &mut impl BitCursor,
        pps: &VvcPpsPrefix,
        sps: &VvcSpsPrefix,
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
            .then(|| b.bit(f.pps_rect_slice_flag))
            .transpose()?;
        let single = rect
            .unwrap_or(true)
            .then(|| b.bit(f.pps_single_slice_per_subpic_flag))
            .transpose()?;
        let count = (single == Some(false))
            .then(|| ue_max(b, f.pps_num_slices_in_pic_minus1, MAX_SLICES - 1))
            .transpose()?;
        let delta = (count.unwrap_or(0) > 1)
            .then(|| disabled(b, f.pps_tile_idx_delta_present_flag))
            .transpose()?;
        let mut widths = Vec::new();
        let mut heights = Vec::new();
        let mut split = Vec::new();
        if let Some(n) = count.filter(|&n| n > 0) {
            if num_tiles == 1 {
                let explicit = ue_max(b, f.pps_num_exp_slices_in_tile, (height - 1).min(n))?;
                let (sizes, total) = axis(
                    b,
                    f.slice,
                    f.pps_exp_slice_height_in_ctus_minus1,
                    explicit,
                    height,
                )?;
                if total != n + 1 {
                    return Err(VvcCodecError::picture(
                        "rectangular slice heights disagree with the PPS slice count",
                    ));
                }
                split = sizes;
            } else {
                // Complete horizontal bands, with the last band inferred.
                // Refuse layouts requiring a tile map before trusting addresses.
                let mut row = 0;
                for i in 0..n {
                    b.scope_indexed(f.slice, i, |b| {
                        if row >= ny - 1 {
                            return Err(VvcCodecError::unsupported(
                                "non-horizontal rectangular slices",
                            ));
                        }
                        if nx > 1 {
                            let w = ue_max(b, f.pps_slice_width_in_tiles_minus1, nx - 1)?;
                            if w + 1 != nx {
                                return Err(VvcCodecError::unsupported("partial tile-row slices"));
                            }
                            widths.push(w);
                        }
                        let h = ue_max(b, f.pps_slice_height_in_tiles_minus1, ny - row - 2)?;
                        if nx == 1 && h == 0 && rh[(row as usize).min(rh.len() - 1)] > 0 {
                            return Err(VvcCodecError::unsupported(
                                "slice subdivision within a tile grid",
                            ));
                        }
                        heights.push(h);
                        row += h + 1;
                        Ok(())
                    })?;
                }
            }
        }
        let filter = (rect == Some(false) || single == Some(true) || count.unwrap_or(0) > 0)
            .then(|| b.bit(f.pps_loop_filter_across_slices_enabled_flag))
            .transpose()?;
        Ok(Self {
            pps_log2_ctu_size_minus5: log2,
            pps_tile_column_width_minus1: cw,
            pps_tile_row_height_minus1: rh,
            pps_loop_filter_across_tiles_enabled_flag: tile_filter,
            pps_rect_slice_flag: rect,
            pps_single_slice_per_subpic_flag: single,
            pps_num_slices_in_pic_minus1: count,
            pps_tile_idx_delta_present_flag: delta,
            pps_slice_width_in_tiles_minus1: widths,
            pps_slice_height_in_tiles_minus1: heights,
            pps_exp_slice_height_in_ctus_minus1: split,
            pps_loop_filter_across_slices_enabled_flag: filter,
            num_tiles,
        })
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
        sps: &VvcSpsPrefix,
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
            sps.sps_chroma_format_idc,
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
    /// Picture output flag is signalled in PH.
    #[wire(domain = Flag)]
    pub pps_output_flag_present_flag: bool,
    /// Explicitly map subpicture identifiers.
    #[wire(domain = Flag)]
    pub pps_subpic_id_mapping_present_flag: bool,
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
}

impl VvcPictureParameters {
    /// Number of consecutively addressed slices (rectangular mode) or tiles (raster mode).
    pub fn address_count(&self) -> u32 {
        match &self.grid {
            None => 1,
            Some(grid) if grid.pps_rect_slice_flag == Some(false) => grid.num_tiles,
            Some(grid) => grid
                .pps_num_slices_in_pic_minus1
                .unwrap_or(0)
                .saturating_add(1),
        }
    }

    pub(super) fn rectangular_tiles(&self, address: u32) -> u32 {
        let Some(g) = &self.grid else { return 1 };
        if g.num_tiles == 1 || g.pps_slice_height_in_tiles_minus1.is_empty() {
            return g.num_tiles;
        }
        let width = g
            .pps_slice_width_in_tiles_minus1
            .first()
            .map_or(1, |v| v + 1);
        match g.pps_slice_height_in_tiles_minus1.get(address as usize) {
            Some(v) => width * (v + 1),
            None => {
                g.num_tiles
                    - width
                        * g.pps_slice_height_in_tiles_minus1
                            .iter()
                            .map(|v| v + 1)
                            .sum::<u32>()
            }
        }
    }

    pub fn raster_scan(&self) -> bool {
        self.grid
            .as_ref()
            .is_some_and(|g| g.pps_rect_slice_flag == Some(false))
    }

    fn decode(b: &mut impl RbspBitCursor, sps: &VvcSpsPrefix) -> VvcCodecResult<Self> {
        let f = &Self::F;
        let prefix = b.scope(VvcPpsPrefix::SCHEMA.root, VvcPpsPrefix::decode)?;
        if prefix.pps_seq_parameter_set_id != sps.sps_seq_parameter_set_id {
            return Err(VvcCodecError::picture("PPS references a different SPS"));
        }
        if prefix.pps_mixed_nalu_types_in_pic_flag {
            return Err(VvcCodecError::unsupported(
                "mixed NAL unit types in a picture",
            ));
        }
        let format = sps
            .sample_format
            .ok_or_else(|| VvcCodecError::unsupported("subpictures"))?;
        let conformance_window = b
            .try_map_bit(f.pps_conformance_window_flag, |present| {
                if present
                    && prefix.pps_pic_width_in_luma_samples == sps.sps_pic_width_max_in_luma_samples
                    && prefix.pps_pic_height_in_luma_samples
                        == sps.sps_pic_height_max_in_luma_samples
                {
                    return Err(VvcCodecError::invalid(
                        f.pps_conformance_window_flag,
                        present,
                    ));
                }
                Ok(present)
            })?
            .then(|| {
                b.scope(VvcPpsWindow::SCHEMA.root, |b| {
                    VvcPpsWindow::decode(b, &prefix, sps)
                })
            })
            .transpose()?;
        let pps_scaling_window_explicit_signalling_flag =
            disabled(b, f.pps_scaling_window_explicit_signalling_flag)?;
        let pps_output_flag_present_flag = b.bit(f.pps_output_flag_present_flag)?;
        let partitions = !b.bit(f.pps_no_pic_partition_flag)?;
        let pps_subpic_id_mapping_present_flag = disabled(b, f.pps_subpic_id_mapping_present_flag)?;
        let grid = partitions
            .then(|| {
                b.scope(VvcTileGrid::SCHEMA.root, |b| {
                    VvcTileGrid::decode(b, &prefix, sps)
                })
            })
            .transpose()?;
        let pps_cabac_init_present_flag = b.bit(f.pps_cabac_init_present_flag)?;
        let mut refs = [0; 2];
        for (i, entry) in refs.iter_mut().enumerate() {
            *entry = b.scope_indexed(f.reference_list, i as u32, |b| {
                bounded_ue(b, f.pps_num_ref_idx_default_active_minus1, 14)
            })?;
        }
        let pps_rpl1_idx_present_flag = b.bit(f.pps_rpl1_idx_present_flag)?;
        let pps_weighted_pred_flag = b.bit(f.pps_weighted_pred_flag)?;
        let pps_weighted_bipred_flag = b.bit(f.pps_weighted_bipred_flag)?;
        let pps_ref_wraparound_enabled_flag = disabled(b, f.pps_ref_wraparound_enabled_flag)?;
        let pps_init_qp_minus26 = se_range(
            b,
            f.pps_init_qp_minus26,
            -26 - 6 * i32::from(format.sps_bitdepth_minus8),
            37,
        )?;
        let pps_cu_qp_delta_enabled_flag = b.bit(f.pps_cu_qp_delta_enabled_flag)?;
        let chroma = b.bit(f.pps_chroma_tool_offsets_present_flag)?;
        let pps_cb_qp_offset = chroma
            .then(|| se_range(b, f.pps_cb_qp_offset, -12, 12))
            .transpose()?;
        let pps_cr_qp_offset = chroma
            .then(|| se_range(b, f.pps_cr_qp_offset, -12, 12))
            .transpose()?;
        let joint = chroma && b.bit(f.pps_joint_cbcr_qp_offset_present_flag)?;
        let pps_joint_cbcr_qp_offset_value = joint
            .then(|| se_range(b, f.pps_joint_cbcr_qp_offset_value, -12, 12))
            .transpose()?;
        let pps_slice_chroma_qp_offsets_present_flag = chroma
            .then(|| b.bit(f.pps_slice_chroma_qp_offsets_present_flag))
            .transpose()?;
        let pps_cu_chroma_qp_offset_list_enabled_flag = chroma
            .then(|| disabled(b, f.pps_cu_chroma_qp_offset_list_enabled_flag))
            .transpose()?;
        let dbf = b.bit(f.pps_deblocking_filter_control_present_flag)?;
        let override_enabled = dbf
            .then(|| b.bit(f.pps_deblocking_filter_override_enabled_flag))
            .transpose()?;
        let dbf_disabled = dbf
            .then(|| b.bit(f.pps_deblocking_filter_disabled_flag))
            .transpose()?;
        let pps_dbf_info_in_ph_flag = (partitions && override_enabled == Some(true))
            .then(|| disabled(b, f.pps_dbf_info_in_ph_flag))
            .transpose()?;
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
        let mut in_ph = |field| partitions.then(|| disabled(b, field)).transpose();
        let pps_rpl_info_in_ph_flag = in_ph(f.pps_rpl_info_in_ph_flag)?;
        let pps_sao_info_in_ph_flag = in_ph(f.pps_sao_info_in_ph_flag)?;
        let pps_alf_info_in_ph_flag = in_ph(f.pps_alf_info_in_ph_flag)?;
        let pps_qp_delta_info_in_ph_flag = in_ph(f.pps_qp_delta_info_in_ph_flag)?;
        let pps_picture_header_extension_present_flag =
            disabled(b, f.pps_picture_header_extension_present_flag)?;
        let pps_slice_header_extension_present_flag =
            disabled(b, f.pps_slice_header_extension_present_flag)?;
        let pps_extension_flag = disabled(b, f.pps_extension_flag)?;
        trailing_bits(b)?;
        Ok(Self {
            prefix,
            conformance_window,
            pps_scaling_window_explicit_signalling_flag,
            pps_output_flag_present_flag,
            pps_subpic_id_mapping_present_flag,
            grid,
            pps_cabac_init_present_flag,
            pps_num_ref_idx_default_active_minus1: refs,
            pps_rpl1_idx_present_flag,
            pps_weighted_pred_flag,
            pps_weighted_bipred_flag,
            pps_ref_wraparound_enabled_flag,
            pps_init_qp_minus26,
            pps_cu_qp_delta_enabled_flag,
            pps_chroma_tool_offsets_present_flag: chroma,
            pps_cb_qp_offset,
            pps_cr_qp_offset,
            pps_joint_cbcr_qp_offset_value,
            pps_slice_chroma_qp_offsets_present_flag,
            pps_cu_chroma_qp_offset_list_enabled_flag,
            pps_deblocking_filter_control_present_flag: dbf,
            pps_deblocking_filter_override_enabled_flag: override_enabled,
            pps_deblocking_filter_disabled_flag: dbf_disabled,
            pps_dbf_info_in_ph_flag,
            pps_luma_beta_offset_div2,
            pps_luma_tc_offset_div2,
            pps_cb_beta_offset_div2,
            pps_cb_tc_offset_div2,
            pps_cr_beta_offset_div2,
            pps_cr_tc_offset_div2,
            pps_rpl_info_in_ph_flag,
            pps_sao_info_in_ph_flag,
            pps_alf_info_in_ph_flag,
            pps_qp_delta_info_in_ph_flag,
            pps_picture_header_extension_present_flag,
            pps_slice_header_extension_present_flag,
            pps_extension_flag,
        })
    }
}

impl WireInspectWith<&VvcSpsPrefix> for VvcPictureParameters {
    type Error = VvcCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(c: &mut C, sps: &VvcSpsPrefix) -> VvcCodecResult<Self> {
        c.rbsp_bits(Self::F.rbsp, c.remaining(), |b| Self::decode(b, sps))
    }
}
