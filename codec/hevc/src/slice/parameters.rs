//! Additional base-layer syntax needed by slice_segment_header().
//! The public parameter-set readers still own their original prefixes.

use wire_codec::{BitCursor, WireCodecError, WireSchema};

use super::{references::ReferenceSets, se, ue};
use crate::{
    errors::{HevcCodecError, HevcCodecResult},
    params::{HevcChromaFormatIdc, HevcPps, HevcSps},
    vui::Vui,
};

/// H.265 §7.3.4. Only sizes 0..3 and matrices 0 and 3 at size 3 are present.
#[derive(WireSchema)]
#[wire_scope(scaling_list_data)]
#[wire_scope(size)]
#[wire_scope(matrix)]
#[wire_scope(coefficient)]
#[wire_transient(scaling_list_pred_mode_flag)]
#[wire_transient(scaling_list_pred_matrix_id_delta)]
#[wire_transient(scaling_list_dc_coef_minus8)]
#[wire_transient(scaling_list_delta_coef)]
struct ScalingList;

fn scaling_list_data(b: &mut impl BitCursor) -> HevcCodecResult<()> {
    let f = ScalingList::F;
    b.scope(f.scaling_list_data, |b| {
        for size in 0..4 {
            b.scope_indexed(f.size, size, |b| -> HevcCodecResult<()> {
                let step = if size == 3 { 3 } else { 1 };
                for matrix in (0..6).step_by(step) {
                    b.scope_indexed(f.matrix, matrix, |b| -> HevcCodecResult<()> {
                        if !b.bit(f.scaling_list_pred_mode_flag)? {
                            ue(
                                b,
                                f.scaling_list_pred_matrix_id_delta,
                                u64::from(matrix) / step as u64,
                            )?;
                        } else {
                            if size > 1 {
                                se(b, f.scaling_list_dc_coef_minus8, -7, 247)?;
                            }
                            let count = if size == 0 { 16 } else { 64 };
                            for i in 0..count {
                                b.scope_indexed(f.coefficient, i, |b| {
                                    se(b, f.scaling_list_delta_coef, -128, 127)
                                })?;
                            }
                        }
                        Ok(())
                    })?;
                }
                Ok(())
            })?;
        }
        Ok(())
    })
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire_transient(log2_min_luma_transform_block_size_minus2)]
#[wire_transient(log2_diff_max_min_luma_transform_block_size)]
#[wire_transient(max_transform_hierarchy_depth_inter)]
#[wire_transient(max_transform_hierarchy_depth_intra)]
#[wire_transient(scaling_list_enabled_flag)]
#[wire_transient(sps_scaling_list_data_present_flag)]
#[wire_transient(amp_enabled_flag)]
#[wire_transient(pcm_enabled_flag)]
#[wire_transient(pcm_sample_bit_depth_luma_minus1)]
#[wire_transient(pcm_sample_bit_depth_chroma_minus1)]
#[wire_transient(log2_min_pcm_luma_coding_block_size_minus3)]
#[wire_transient(log2_diff_max_min_pcm_luma_coding_block_size)]
#[wire_transient(pcm_loop_filter_disabled_flag)]
#[wire_transient(strong_intra_smoothing_enabled_flag)]
#[wire_transient(vui_parameters_present_flag)]
#[wire_scope(vui_parameters)]
#[wire_transient(sps_extension_present_flag)]
#[wire_transient(sps_range_extension_flag)]
#[wire_transient(sps_multilayer_extension_flag)]
#[wire_transient(sps_3d_extension_flag)]
#[wire_transient(sps_extension_4bits)]
pub(crate) struct SliceSps {
    #[wire(skip)]
    pub(crate) sps: HevcSps,
    #[wire(skip)]
    pub(crate) poc_lsb_bits: u32,
    #[wire(skip)]
    pub(crate) max_dec_pic_buffering: u8,
    #[wire(skip)]
    pub(crate) pic_size_in_ctbs: u64,
    #[wire(skip)]
    pub(super) pic_height_in_ctbs: u64,
    pub(super) sample_adaptive_offset_enabled_flag: bool,
    pub(super) sps_temporal_mvp_enabled_flag: bool,
    pub(super) sps_scc_extension_flag: bool,
    #[wire(skip)]
    pub(super) rps: ReferenceSets,
    #[wire(skip)]
    pub(crate) vui: Vui,
}

impl SliceSps {
    pub(crate) fn decode_rbsp<C: BitCursor>(b: &mut C) -> HevcCodecResult<Self> {
        let sps = HevcSps::decode_rbsp(b)?;
        let f = HevcSps::F;
        let poc_lsb_bits = b.try_map_ue(f.log2_max_pic_order_cnt_lsb_minus4, |v| {
            if v > 12 {
                return Err(WireCodecError::InvalidData(
                    "HEVC POC width exceeds 16 bits",
                ));
            }
            Ok(v as u32 + 4)
        })?;
        let all = b.bit(f.sps_sub_layer_ordering_info_present_flag)?;
        let max = u32::from(sps.max_sub_layers_minus1.get());
        let mut max_dec_pic_buffering = 0;
        for layer in (if all { 0 } else { max })..=max {
            max_dec_pic_buffering = b.scope_indexed(f.sub_layer_ordering, layer, |r| {
                let buffering = ue(r, f.sps_max_dec_pic_buffering_minus1, 15)?;
                ue(r, f.sps_max_num_reorder_pics, buffering)?;
                ue(r, f.sps_max_latency_increase_plus1, u64::from(u32::MAX) - 1)?;
                Ok::<_, HevcCodecError>(buffering as u8 + 1)
            })?;
        }
        let min_log2 = b.try_map_ue(f.log2_min_luma_coding_block_size_minus3, |v| {
            if v > 3 {
                return Err(WireCodecError::InvalidData(
                    "HEVC minimum coding block exceeds 64",
                ));
            }
            Ok(v + 3)
        })?;
        let size = b.try_map_ue(f.log2_diff_max_min_luma_coding_block_size, |v| {
            if v > 6 - min_log2 {
                return Err(WireCodecError::InvalidData("HEVC CTB size exceeds 64"));
            }
            Ok(1u64 << (min_log2 + v))
        })?;
        // Addressing uses coded dimensions, before the conformance crop.
        let cols = u64::from(sps.pic_width_in_luma_samples.get()).div_ceil(size);
        let rows = u64::from(sps.pic_height_in_luma_samples.get()).div_ceil(size);

        let f = Self::F;
        let ctb_log2 = u64::from(size.ilog2());
        let min_tb_log2 = ue(b, f.log2_min_luma_transform_block_size_minus2, min_log2 - 3)? + 2;
        ue(
            b,
            f.log2_diff_max_min_luma_transform_block_size,
            ctb_log2.min(5) - min_tb_log2,
        )?;
        ue(
            b,
            f.max_transform_hierarchy_depth_inter,
            ctb_log2 - min_tb_log2,
        )?;
        ue(
            b,
            f.max_transform_hierarchy_depth_intra,
            ctb_log2 - min_tb_log2,
        )?;
        if b.bit(f.scaling_list_enabled_flag)? && b.bit(f.sps_scaling_list_data_present_flag)? {
            scaling_list_data(b)?;
        }
        b.bit(f.amp_enabled_flag)?;
        let sample_adaptive_offset_enabled_flag = b.bit(f.sample_adaptive_offset_enabled_flag)?;
        if b.bit(f.pcm_enabled_flag)? {
            let chroma = !sps.separate_colour_plane_flag
                && sps.chroma_format_idc != HevcChromaFormatIdc::Monochrome;
            for (field, depth) in [
                (f.pcm_sample_bit_depth_luma_minus1, Some(sps.bit_depth_luma)),
                (
                    f.pcm_sample_bit_depth_chroma_minus1,
                    chroma.then_some(sps.bit_depth_chroma),
                ),
            ] {
                b.try_map_bits(field, 4, |v| {
                    if depth.is_some_and(|depth| v >= u64::from(depth.get())) {
                        return Err(WireCodecError::InvalidData(
                            "HEVC PCM sample depth exceeds coded bit depth",
                        ));
                    }
                    Ok(v)
                })?;
            }
            let max_pcm = ctb_log2.min(5) - 3;
            let min_pcm = ue(b, f.log2_min_pcm_luma_coding_block_size_minus3, max_pcm)?;
            ue(
                b,
                f.log2_diff_max_min_pcm_luma_coding_block_size,
                max_pcm - min_pcm,
            )?;
            b.bit(f.pcm_loop_filter_disabled_flag)?;
        }
        let rps = ReferenceSets::decode_sps(b, poc_lsb_bits)?;
        let sps_temporal_mvp_enabled_flag = b.bit(f.sps_temporal_mvp_enabled_flag)?;
        b.bit(f.strong_intra_smoothing_enabled_flag)?;
        let vui = if b.bit(f.vui_parameters_present_flag)? {
            b.scope(f.vui_parameters, |b| Vui::decode(b, max))?
        } else {
            Vui::default()
        };
        // Read the extension selector even when profile_idc is unspecified.
        // The extension bodies remain on the enclosing EBSP payload.
        let sps_scc_extension_flag = if b.bit(f.sps_extension_present_flag)? {
            b.bit(f.sps_range_extension_flag)?;
            b.bit(f.sps_multilayer_extension_flag)?;
            b.bit(f.sps_3d_extension_flag)?;
            let scc = b.bit(f.sps_scc_extension_flag)?;
            b.bits(f.sps_extension_4bits, 4)?;
            scc
        } else {
            false
        };
        Ok(Self {
            sps,
            poc_lsb_bits,
            max_dec_pic_buffering,
            pic_size_in_ctbs: cols * rows,
            pic_height_in_ctbs: rows,
            sample_adaptive_offset_enabled_flag,
            sps_temporal_mvp_enabled_flag,
            sps_scc_extension_flag,
            rps,
            vui,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, WireSchema)]
#[wire_transient(sign_data_hiding_enabled_flag)]
#[wire_transient(constrained_intra_pred_flag)]
#[wire_transient(transform_skip_enabled_flag)]
#[wire_transient(cu_qp_delta_enabled_flag)]
#[wire_transient(diff_cu_qp_delta_depth)]
#[wire_transient(transquant_bypass_enabled_flag)]
#[wire_transient(uniform_spacing_flag)]
#[wire_scope(column)]
#[wire_transient(column_width_minus1)]
#[wire_scope(row)]
#[wire_transient(row_height_minus1)]
#[wire_transient(loop_filter_across_tiles_enabled_flag)]
#[wire_transient(deblocking_filter_control_present_flag)]
#[wire_transient(pps_beta_offset_div2)]
#[wire_transient(pps_tc_offset_div2)]
#[wire_transient(pps_scaling_list_data_present_flag)]
#[wire_transient(log2_parallel_merge_level_minus2)]
#[wire_transient(pps_extension_present_flag)]
#[wire_transient(pps_range_extension_flag)]
#[wire_transient(pps_multilayer_extension_flag)]
#[wire_transient(pps_3d_extension_flag)]
#[wire_transient(pps_scc_extension_flag)]
#[wire_transient(pps_extension_4bits)]
#[wire_scope(pps_range_extension)]
#[wire_transient(log2_max_transform_skip_block_size_minus2)]
#[wire_transient(cross_component_prediction_enabled_flag)]
#[wire_transient(diff_cu_chroma_qp_offset_depth)]
#[wire_transient(chroma_qp_offset_list_len_minus1)]
#[wire_scope(chroma_offset)]
#[wire_transient(cb_qp_offset_list)]
#[wire_transient(cr_qp_offset_list)]
#[wire_transient(log2_sao_offset_scale_luma)]
#[wire_transient(log2_sao_offset_scale_chroma)]
#[wire_scope(rbsp_trailing_bits)]
#[wire_transient(rbsp_stop_one_bit)]
#[wire_transient(rbsp_alignment_zero_bit)]
pub(crate) struct SlicePps {
    #[wire(skip)]
    pub(crate) pps: HevcPps,
    pub(super) cabac_init_present_flag: bool,
    pub(super) num_ref_idx_l0_default_active_minus1: u8,
    pub(super) num_ref_idx_l1_default_active_minus1: u8,
    pub(super) init_qp_minus26: i64,
    pub(super) pps_cb_qp_offset: i64,
    pub(super) pps_cr_qp_offset: i64,
    pub(super) pps_slice_chroma_qp_offsets_present_flag: bool,
    pub(super) weighted_pred_flag: bool,
    pub(super) weighted_bipred_flag: bool,
    pub(super) tiles_enabled_flag: bool,
    pub(super) entropy_coding_sync_enabled_flag: bool,
    pub(super) num_tile_columns_minus1: u32,
    pub(super) num_tile_rows_minus1: u32,
    pub(super) pps_loop_filter_across_slices_enabled_flag: bool,
    pub(super) deblocking_filter_override_enabled_flag: bool,
    pub(super) pps_deblocking_filter_disabled_flag: bool,
    pub(super) lists_modification_present_flag: bool,
    pub(super) slice_segment_header_extension_present_flag: bool,
    pub(super) chroma_qp_offset_list_enabled_flag: bool,
}

impl SlicePps {
    /// H.265 §7.3.2.3.1. The PPS can arrive before its SPS, so use the
    /// widest supported bounds for values depending on bit depth or CTB size.
    pub(crate) fn decode_rbsp<C: BitCursor>(b: &mut C) -> HevcCodecResult<Self> {
        let f = Self::F;
        let mut out = Self {
            pps: HevcPps::decode_rbsp(b)?,
            ..Self::default()
        };
        b.bit(f.sign_data_hiding_enabled_flag)?;
        out.cabac_init_present_flag = b.bit(f.cabac_init_present_flag)?;
        out.num_ref_idx_l0_default_active_minus1 =
            ue(b, f.num_ref_idx_l0_default_active_minus1, 14)? as u8;
        out.num_ref_idx_l1_default_active_minus1 =
            ue(b, f.num_ref_idx_l1_default_active_minus1, 14)? as u8;
        out.init_qp_minus26 = se(b, f.init_qp_minus26, -74, 25)?;
        b.bit(f.constrained_intra_pred_flag)?;
        let transform_skip = b.bit(f.transform_skip_enabled_flag)?;
        if b.bit(f.cu_qp_delta_enabled_flag)? {
            ue(b, f.diff_cu_qp_delta_depth, 3)?;
        }
        out.pps_cb_qp_offset = se(b, f.pps_cb_qp_offset, -12, 12)?;
        out.pps_cr_qp_offset = se(b, f.pps_cr_qp_offset, -12, 12)?;
        out.pps_slice_chroma_qp_offsets_present_flag =
            b.bit(f.pps_slice_chroma_qp_offsets_present_flag)?;
        out.weighted_pred_flag = b.bit(f.weighted_pred_flag)?;
        out.weighted_bipred_flag = b.bit(f.weighted_bipred_flag)?;
        b.bit(f.transquant_bypass_enabled_flag)?;
        out.tiles_enabled_flag = b.bit(f.tiles_enabled_flag)?;
        out.entropy_coding_sync_enabled_flag = b.bit(f.entropy_coding_sync_enabled_flag)?;
        if out.tiles_enabled_flag {
            // Annex A: at most 20 columns and 22 rows.
            out.num_tile_columns_minus1 = ue(b, f.num_tile_columns_minus1, 19)? as u32;
            out.num_tile_rows_minus1 = ue(b, f.num_tile_rows_minus1, 21)? as u32;
            if !b.bit(f.uniform_spacing_flag)? {
                for i in 0..out.num_tile_columns_minus1 {
                    b.scope_indexed(f.column, i, |b| {
                        ue(b, f.column_width_minus1, u64::from(u32::MAX))
                    })?;
                }
                for i in 0..out.num_tile_rows_minus1 {
                    b.scope_indexed(f.row, i, |b| {
                        ue(b, f.row_height_minus1, u64::from(u32::MAX))
                    })?;
                }
            }
            b.bit(f.loop_filter_across_tiles_enabled_flag)?;
        }
        out.pps_loop_filter_across_slices_enabled_flag =
            b.bit(f.pps_loop_filter_across_slices_enabled_flag)?;
        if b.bit(f.deblocking_filter_control_present_flag)? {
            out.deblocking_filter_override_enabled_flag =
                b.bit(f.deblocking_filter_override_enabled_flag)?;
            out.pps_deblocking_filter_disabled_flag =
                b.bit(f.pps_deblocking_filter_disabled_flag)?;
            if !out.pps_deblocking_filter_disabled_flag {
                se(b, f.pps_beta_offset_div2, -6, 6)?;
                se(b, f.pps_tc_offset_div2, -6, 6)?;
            }
        }
        if b.bit(f.pps_scaling_list_data_present_flag)? {
            scaling_list_data(b)?;
        }
        out.lists_modification_present_flag = b.bit(f.lists_modification_present_flag)?;
        ue(b, f.log2_parallel_merge_level_minus2, 4)?;
        out.slice_segment_header_extension_present_flag =
            b.bit(f.slice_segment_header_extension_present_flag)?;
        if b.bit(f.pps_extension_present_flag)? {
            let range = b.bit(f.pps_range_extension_flag)?;
            let multilayer = b.bit(f.pps_multilayer_extension_flag)?;
            let three_d = b.bit(f.pps_3d_extension_flag)?;
            let scc = b.bit(f.pps_scc_extension_flag)?;
            let reserved = b.bits(f.pps_extension_4bits, 4)?;
            if range {
                out.chroma_qp_offset_list_enabled_flag = b.scope(f.pps_range_extension, |b| {
                    Self::range_extension(b, transform_skip)
                })?;
            }
            if multilayer || three_d || scc || reserved != 0 {
                return Err(WireCodecError::InvalidData(
                    "unsupported HEVC PPS extension (multilayer, 3D, SCC or reserved)",
                )
                .into());
            }
        }
        b.scope(f.rbsp_trailing_bits, |b| {
            b.try_map_bit(f.rbsp_stop_one_bit, |v| {
                v.then_some(()).ok_or(WireCodecError::InvalidData(
                    "expected PPS rbsp_stop_one_bit",
                ))
            })?;
            if b.has_bits(8) {
                return Err(WireCodecError::InvalidData(
                    "unexpected bytes after PPS rbsp_stop_one_bit",
                ));
            }
            let alignment = (1..8).rev().find(|&n| b.has_bits(n)).unwrap_or(0);
            if alignment != 0 {
                b.try_map_bits(f.rbsp_alignment_zero_bit, alignment as u32, |v| {
                    (v == 0)
                        .then_some(())
                        .ok_or(WireCodecError::InvalidData("nonzero PPS alignment bits"))
                })?;
            }
            Ok(())
        })?;
        Ok(out)
    }

    fn range_extension(b: &mut impl BitCursor, transform_skip: bool) -> HevcCodecResult<bool> {
        let f = Self::F;
        if transform_skip {
            ue(b, f.log2_max_transform_skip_block_size_minus2, 3)?;
        }
        b.bit(f.cross_component_prediction_enabled_flag)?;
        let enabled = b.bit(f.chroma_qp_offset_list_enabled_flag)?;
        if enabled {
            ue(b, f.diff_cu_chroma_qp_offset_depth, 3)?;
            let last = ue(b, f.chroma_qp_offset_list_len_minus1, 5)? as u32;
            for i in 0..=last {
                b.scope_indexed(f.chroma_offset, i, |b| -> HevcCodecResult<()> {
                    se(b, f.cb_qp_offset_list, -12, 12)?;
                    se(b, f.cr_qp_offset_list, -12, 12)?;
                    Ok(())
                })?;
            }
        }
        ue(b, f.log2_sao_offset_scale_luma, 6)?;
        ue(b, f.log2_sao_offset_scale_chroma, 6)?;
        Ok(enabled)
    }
}

#[cfg(test)]
mod tests {
    use wire_codec::{BitWrite, MsbBitWriter, NodeStatus, RbspBitReader, inspect_rbsp};

    use super::*;
    use crate::ptl::{HevcProfileTierLevel, HevcSubLayerCountMinus1};

    fn write_scaling_list(w: &mut MsbBitWriter) {
        // 16 explicit deltas in the first matrix and 64 plus DC in the last.
        // The 18 intervening matrices use the default predictor.
        w.write_bit(true);
        for _ in 0..16 {
            w.write_se(-1).unwrap();
        }
        for _ in 0..18 {
            w.write_bit(false);
            w.write_ue(0).unwrap();
        }
        w.write_bit(true);
        w.write_se(8).unwrap();
        for _ in 0..64 {
            w.write_se(0).unwrap();
        }
    }

    #[test]
    fn sps_scaling_pcm_and_reference_flags_stay_aligned() {
        let mut w = MsbBitWriter::new();
        w.write_bits(8, 1).unwrap(); // VPS 0, one sub-layer, temporal ID nesting
        HevcProfileTierLevel::default().encode_rbsp(&mut w, HevcSubLayerCountMinus1::ZERO);
        for v in [0, 1, 640, 360] {
            w.write_ue(v).unwrap();
        }
        w.write_bit(false); // no crop
        for v in [0, 0, 4] {
            // 8-bit samples, 8-bit POC
            w.write_ue(v).unwrap();
        }
        w.write_bit(false);
        for v in [1, 0, 0, 0, 3, 0, 3, 0, 0] {
            // ordering, 64x64 CTBs, transforms
            w.write_ue(v).unwrap();
        }
        w.write_bits(2, 3).unwrap();
        write_scaling_list(&mut w);
        w.write_bits(3, 0b011).unwrap(); // AMP off, SAO and PCM enabled
        w.write_bits(8, 0x77).unwrap();
        w.write_ue(0).unwrap();
        w.write_ue(2).unwrap();
        w.write_bit(true); // no PCM loop filter
        w.write_ue(0).unwrap(); // no short-term RPS
        w.write_bits(5, 0b01100).unwrap(); // no long-term refs, MVP, smoothing, no VUI/extensions
        w.write_rbsp_trailing_bits();
        let raw = w.into_ebsp_bytes();
        let plain = SliceSps::decode_rbsp(&mut RbspBitReader::new(&raw)).unwrap();
        let report = inspect_rbsp(HevcSps::F.sps_rbsp, &raw, |b| SliceSps::decode_rbsp(b));
        assert_eq!(report.parsed.unwrap(), plain);
        assert_eq!((plain.pic_size_in_ctbs, plain.pic_height_in_ctbs), (60, 6));
        assert!(plain.sample_adaptive_offset_enabled_flag && plain.sps_temporal_mvp_enabled_flag);
        for path in [
            "scaling_list_data.size[0].matrix[0].coefficient[15].scaling_list_delta_coef",
            "scaling_list_data.size[3].matrix[3].coefficient[63].scaling_list_delta_coef",
            "pcm_loop_filter_disabled_flag",
            "strong_intra_smoothing_enabled_flag",
        ] {
            assert!(report.tree.find_by_path(path).is_some(), "{path}");
        }
    }

    fn extended_pps(columns_minus1: u64, extensions: u64, offsets_minus1: u64) -> Vec<u8> {
        let mut w = MsbBitWriter::new();
        w.write_ue(0).unwrap();
        w.write_ue(0).unwrap();
        w.write_bits(7, 1).unwrap(); // five prefix bits, sign hiding off, CABAC init present
        w.write_ue(2).unwrap();
        w.write_ue(1).unwrap();
        w.write_se(-4).unwrap();
        w.write_bits(3, 0b011).unwrap(); // transform skip and CU QP delta
        w.write_ue(1).unwrap();
        w.write_se(-2).unwrap();
        w.write_se(3).unwrap();
        w.write_bits(6, 0b111010).unwrap(); // chroma offsets, weighted P/B, tiles without WPP
        w.write_ue(columns_minus1).unwrap();
        w.write_ue(1).unwrap();
        w.write_bit(false); // non-uniform tiles
        w.write_ue(2).unwrap();
        w.write_ue(3).unwrap();
        w.write_bits(5, 0b11110).unwrap(); // across tiles/slices, deblocking on with override
        w.write_se(-1).unwrap();
        w.write_se(2).unwrap();
        w.write_bit(true);
        write_scaling_list(&mut w);
        w.write_bit(true); // lists_modification_present_flag
        w.write_ue(0).unwrap();
        w.write_bits(2, 3).unwrap(); // slice header extension and PPS extension
        w.write_bits(8, extensions).unwrap();
        w.write_ue(1).unwrap(); // max transform skip block size
        w.write_bits(2, 1).unwrap(); // chroma QP list enabled
        w.write_ue(0).unwrap();
        w.write_ue(offsets_minus1).unwrap();
        for v in [-12, 12, 1, -1] {
            w.write_se(v).unwrap();
        }
        w.write_ue(0).unwrap();
        w.write_ue(0).unwrap();
        w.write_rbsp_trailing_bits();
        w.into_ebsp_bytes().to_vec()
    }

    #[test]
    fn pps_tiles_deblocking_scaling_and_range_extensions_share_the_wire_reader() {
        let raw = extended_pps(1, 0x80, 1);
        let plain = SlicePps::decode_rbsp(&mut RbspBitReader::new(&raw)).unwrap();
        let report = inspect_rbsp(HevcPps::F.pps_rbsp, &raw, |b| SlicePps::decode_rbsp(b));
        assert_eq!(report.parsed.unwrap(), plain);
        assert_eq!(
            (plain.num_tile_columns_minus1, plain.num_tile_rows_minus1),
            (1, 1)
        );
        assert_eq!(
            (
                plain.init_qp_minus26,
                plain.pps_cb_qp_offset,
                plain.pps_cr_qp_offset
            ),
            (-4, -2, 3)
        );
        assert!(plain.weighted_pred_flag && plain.weighted_bipred_flag);
        assert!(
            plain.deblocking_filter_override_enabled_flag
                && !plain.pps_deblocking_filter_disabled_flag
        );
        assert!(
            plain.slice_segment_header_extension_present_flag
                && plain.chroma_qp_offset_list_enabled_flag
        );
        for path in [
            "column[0].column_width_minus1",
            "row[0].row_height_minus1",
            "pps_range_extension.log2_max_transform_skip_block_size_minus2",
            "pps_range_extension.chroma_offset[1].cr_qp_offset_list",
            "rbsp_trailing_bits.rbsp_stop_one_bit",
        ] {
            assert!(report.tree.find_by_path(path).is_some(), "{path}");
        }
    }

    #[test]
    fn invalid_arrays_and_unsupported_extensions_stop_at_known_syntax() {
        for (raw, path) in [
            (extended_pps(20, 0x80, 1), "num_tile_columns_minus1"),
            (
                extended_pps(1, 0x80, 6),
                "pps_range_extension.chroma_qp_offset_list_len_minus1",
            ),
        ] {
            let report = inspect_rbsp(HevcPps::F.pps_rbsp, &raw, |b| SlicePps::decode_rbsp(b));
            assert!(report.parsed.is_err());
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(report.tree.diagnostics[0].node_id, node.id);
        }
        let raw = extended_pps(1, 0x90, 1);
        let report = inspect_rbsp(HevcPps::F.pps_rbsp, &raw, |b| SlicePps::decode_rbsp(b));
        assert!(report.parsed.is_err());
        assert!(
            report
                .tree
                .find_by_path("pps_range_extension.log2_sao_offset_scale_chroma")
                .is_some()
        );
        assert!(report.tree.find_by_path("rbsp_trailing_bits").is_none());
        // Matrix 0 cannot refer to an earlier matrix.
        let report = inspect_rbsp(HevcPps::F.pps_rbsp, &[0b0010_0000], |b| {
            scaling_list_data(b)
        });
        assert!(report.parsed.is_err());
        let path = "scaling_list_data.size[0].matrix[0].scaling_list_pred_matrix_id_delta";
        assert_eq!(
            report.tree.find_by_path(path).unwrap().status,
            NodeStatus::Invalid
        );
    }

    #[test]
    fn minimal_pps_needs_a_complete_stop_bit_and_zero_alignment() {
        let raw = HevcPps::default().to_nalu().payload;
        let parse = |raw: &[u8]| SlicePps::decode_rbsp(&mut RbspBitReader::new(raw));
        assert_eq!(parse(&raw).unwrap(), SlicePps::default());
        assert!(parse(&raw[..raw.len() - 1]).is_err());
        let mut invalid = raw.to_vec();
        *invalid.last_mut().unwrap() |= 1;
        assert!(parse(&invalid).is_err());
        *invalid.last_mut().unwrap() &= !3;
        assert!(parse(&invalid).is_err());
        assert!(parse(&[raw.as_ref(), &[0u8]].concat()).is_err());
    }
}
