//! Additional base-layer syntax needed by slice_segment_header().
//! The public parameter-set readers still own their original prefixes.

use wire_codec::{BitCursor, WireCodecError, WireSchema};

use super::{references::ReferenceSets, screen, se, ue};
use crate::{
    errors::{HevcCodecError, HevcCodecResult},
    params::{HevcChromaFormatIdc, HevcPps, HevcSps},
    vui::Vui,
};

/// HEVC scaling list data. At size 3 only matrices 0 and 3 are present.
#[derive(WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "7.3.4")]
#[wire_scope(
    scaling_list_data,
    doc = "Quantization scaling list tables across all four transform sizes (4x4, 8x8, 16x16, and 32x32)."
)]
#[wire_scope(
    size,
    doc = "Scaling list group indexed by transform size ID (0 = 4x4, 1 = 8x8, 2 = 16x16, 3 = 32x32)."
)]
#[wire_scope(
    matrix,
    doc = "Single scaling matrix indexed by matrix ID (0..=5 for 4x4..16x16, 0 and 3 for 32x32, intra then inter)."
)]
#[wire_scope(
    coefficient,
    doc = "Indexed wrapper for each explicitly coded scaling coefficient delta in diagonal scan order (16 for 4x4, 64 otherwise)."
)]
#[wire_transient(
    scaling_list_pred_mode_flag,
    domain = Flag,
    doc = "False copies a default or earlier matrix via prediction delta. True signals explicit coefficient deltas."
)]
#[wire_transient(
    scaling_list_pred_matrix_id_delta,
    domain = Numeric,
    doc = "Matrix copy offset (0 selects the inferred default, nonzero copies matrix_id - delta * step, with step 3 at 32x32 and 1 otherwise)."
)]
#[wire_transient(
    scaling_list_dc_coef_minus8,
    domain = Numeric,
    doc = "Signed DC scaling coefficient minus 8 (-7..=247, yielding 1..=255) for explicit 16x16 and 32x32 matrices, also seeds the first coefficient."
)]
#[wire_transient(
    scaling_list_delta_coef,
    domain = Numeric,
    doc = "Signed delta (-128..=127) added modulo 256 to the previous coefficient to derive a nonzero (1..=255) scaling entry."
)]
struct ScalingList;

// Table 7-6 in diagonal scan order, intra then inter.
const DEFAULT_SCALE: [[u8; 64]; 2] = [
    [
        16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 17, 16, 17, 16, 17, 18, 17, 18, 18, 17, 18, 21, 19,
        20, 21, 20, 19, 21, 24, 22, 22, 24, 24, 22, 22, 24, 25, 25, 27, 30, 27, 25, 25, 29, 31, 35,
        35, 31, 29, 36, 41, 44, 41, 36, 47, 54, 54, 47, 65, 70, 65, 88, 88, 115,
    ],
    [
        16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 17, 17, 17, 17, 17, 18, 18, 18, 18, 18, 18, 20, 20,
        20, 20, 20, 20, 20, 24, 24, 24, 24, 24, 24, 24, 24, 25, 25, 25, 25, 25, 25, 25, 28, 28, 28,
        28, 28, 28, 33, 33, 33, 33, 33, 41, 41, 41, 41, 54, 54, 54, 71, 71, 91,
    ],
];

/// Resolved values in diagonal scan order, including copied defaults.
/// The 16x16 and 32x32 transforms have a separate DC scale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ScalingMatrix {
    pub dc: u8,
    pub coefficients: [u8; 64],
}

impl ScalingMatrix {
    pub(crate) const fn inferred(size: usize, id: usize) -> Self {
        Self {
            dc: 16,
            coefficients: if size == 0 {
                [16; 64]
            } else {
                DEFAULT_SCALE[(id >= 3) as usize]
            },
        }
    }
}

pub(crate) type ScalingLists = Box<[[ScalingMatrix; 6]; 4]>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Pcm {
    pub depths: [u8; 2],
    pub min_log2: u8,
    pub max_log2: u8,
    pub filter_disabled: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RangeTools {
    pub skip_rotation: bool,
    pub skip_context: bool,
    pub implicit_rdpcm: bool,
    pub explicit_rdpcm: bool,
    pub extended_precision: bool,
    pub intra_smoothing_disabled: bool,
    pub high_precision_offsets: bool,
    pub persistent_rice: bool,
    pub bypass_alignment: bool,
}

fn scaling_list_data(b: &mut impl BitCursor) -> HevcCodecResult<ScalingLists> {
    // Resolve the source matrix before applying prediction (7-42, 7-43).
    // An inter list can copy an intra default, including through a chain.
    let mut lists = Box::new(std::array::from_fn(|size| {
        std::array::from_fn(|id| ScalingMatrix::inferred(size, id))
    }));
    let f = ScalingList::F;
    b.scope(f.scaling_list_data, |b| {
        for size in 0..4 {
            b.scope_indexed(f.size, size, |b| -> HevcCodecResult<()> {
                let step = if size == 3 { 3 } else { 1 };
                for matrix in (0..6).step_by(step) {
                    b.scope_indexed(f.matrix, matrix, |b| -> HevcCodecResult<()> {
                        let row = &mut lists[size as usize];
                        let index = matrix as usize;
                        if !b.bit(f.scaling_list_pred_mode_flag)? {
                            let back = ue(
                                b,
                                f.scaling_list_pred_matrix_id_delta,
                                u64::from(matrix) / step as u64,
                            )? as usize
                                * step;
                            if back != 0 {
                                row[index] = row[index - back];
                            }
                        } else {
                            let dc = if size > 1 {
                                (se(b, f.scaling_list_dc_coef_minus8, -7, 247)? + 8) as u8
                            } else {
                                8
                            };
                            let mut coefficients = [0; 64];
                            let mut next = dc;
                            let count = if size == 0 { 16 } else { 64 };
                            for i in 0..count {
                                next = b.scope_indexed(f.coefficient, i, |b| {
                                    b.try_map_se(f.scaling_list_delta_coef, |delta| {
                                        let delta = i8::try_from(delta).map_err(|_| {
                                            WireCodecError::InvalidData(
                                                "HEVC scaling list delta outside -128..=127",
                                            )
                                        })?;
                                        let coefficient = next.wrapping_add_signed(delta);
                                        if coefficient == 0 {
                                            return Err(WireCodecError::InvalidData(
                                                "zero HEVC scaling list coefficient",
                                            ));
                                        }
                                        Ok(coefficient)
                                    })
                                })?;
                                coefficients[i as usize] = next;
                            }
                            row[index] = ScalingMatrix { dc, coefficients };
                        }
                        Ok(())
                    })?;
                }
                Ok(())
            })?;
        }
        Ok(lists)
    })
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "7.3.2.2.1", semantics = "7.4.3.2.1")]
#[wire_transient(
    log2_min_luma_transform_block_size_minus2,
    domain = Numeric,
    doc = "Base-2 logarithm minus 2 of the minimum luma transform block size, yielding 2^(value + 2) samples (strictly smaller than the minimum coding block)."
)]
#[wire_transient(
    log2_diff_max_min_luma_transform_block_size,
    domain = Numeric,
    doc = "Difference between base-2 logarithms of the maximum and minimum luma transform block sizes (max at most min(CTB size, 32))."
)]
#[wire_transient(
    sps_scaling_list_data_present_flag,
    domain = Flag,
    doc = "Present when scaling_list_enabled_flag is set. True if custom scaling_list_data syntax follows in the SPS."
)]
#[wire_transient(
    pcm_enabled_flag,
    domain = Flag,
    doc = "Enables I_PCM coding units and gates the PCM sample bit depths, block size bounds, and loop-filter flag in the SPS."
)]
#[wire_transient(
    pcm_sample_bit_depth_luma_minus1,
    domain = Numeric,
    doc = "Luma PCM sample bit depth minus 1 (4-bit unsigned, yielding 1..=bit_depth_luma bits per sample)."
)]
#[wire_transient(
    pcm_sample_bit_depth_chroma_minus1,
    domain = Numeric,
    doc = "Chroma PCM sample bit depth minus 1 (4-bit unsigned, at most bit_depth_chroma when chroma is jointly coded)."
)]
#[wire_transient(
    log2_min_pcm_luma_coding_block_size_minus3,
    domain = Numeric,
    doc = "Base-2 logarithm minus 3 of the minimum luma coding block size for I_PCM blocks (yielding 2^(value + 3) samples, up to 32)."
)]
#[wire_transient(
    log2_diff_max_min_pcm_luma_coding_block_size,
    domain = Numeric,
    doc = "Difference between base-2 logarithms of the maximum and minimum I_PCM luma coding block sizes."
)]
#[wire_transient(
    pcm_loop_filter_disabled_flag,
    domain = Flag,
    doc = "Disables deblocking and SAO loop filtering on reconstructed samples inside I_PCM coding units."
)]
#[wire_transient(
    vui_parameters_present_flag,
    domain = Flag,
    doc = "True if the vui_parameters syntax structure is present in this SPS."
)]
#[wire_scope(
    vui_parameters,
    doc = "Video Usability Information (VUI) block containing display geometry, colour signalling, timing, HRD, and bitstream restrictions."
)]
#[wire_transient(
    sps_extension_present_flag,
    domain = Flag,
    doc = "True if SPS extension selector flags and any enabled extension syntax payloads follow."
)]
#[wire_transient(
    sps_range_extension_flag,
    domain = Flag,
    doc = "True if the sps_range_extension syntax block follows the SPS extension selector flags."
)]
#[wire_scope(
    sps_multilayer_extension,
    syntax = "Annex F.7.3.2.2.4",
    semantics = "Annex F.7.4.3.2.4",
    doc = "Sequence-level constraints on motion prediction between views."
)]
#[wire_transient(
    inter_view_mv_vert_constraint_flag,
    domain = Flag,
    syntax = "Annex F.7.3.2.2.4",
    semantics = "Annex F.7.4.3.2.4",
    doc = "Restricts the vertical component of inter-view motion vectors to zero when set."
)]
#[wire_transient(
    sps_3d_extension_flag,
    domain = Flag,
    doc = "True if the SPS 3D extension syntax follows in the SPS extension area."
)]
#[wire_transient(
    sps_extension_4bits,
    domain = Reserved,
    doc = "Four bits reserved for future sequence parameter set extensions, set to zero in this edition."
)]
#[wire_transient(
    sps_scc_extension_flag,
    domain = Flag,
    doc = "Signals the presence of the SPS screen content coding extension."
)]
#[wire_scope(
    sps_scc_extension,
    syntax = "7.3.2.2.3",
    semantics = "7.4.3.2.3",
    doc = "Sequence-level screen content tools, palette limits and motion vector precision control."
)]
#[wire_scope(
    rbsp_trailing_bits,
    syntax = "7.3.2.11",
    semantics = "7.4.3.11",
    doc = "Stop bit and zero padding ending the sequence parameter set at a byte boundary."
)]
#[wire_scope(
    sps_range_extension,
    doc = "Format range extension tool flags governing transform skip, RDPCM, extended precision, and CABAC options."
)]
#[wire_transient(
    transform_skip_rotation_enabled_flag,
    domain = Flag,
    doc = "Enables 180-degree rotation of 4x4 intra residual blocks using transform skip or transquant bypass."
)]
#[wire_transient(
    transform_skip_context_enabled_flag,
    domain = Flag,
    doc = "Enables a dedicated significance-map context model for transform-skipped and bypass blocks."
)]
#[wire_transient(
    implicit_rdpcm_enabled_flag,
    domain = Flag,
    doc = "Enables implicit residual DPCM for horizontal or vertical intra prediction with transform skip or transquant bypass."
)]
#[wire_transient(
    explicit_rdpcm_enabled_flag,
    domain = Flag,
    doc = "Allows inter blocks using transform skip or transquant bypass to signal residual DPCM and its direction."
)]
#[wire_transient(
    extended_precision_processing_flag,
    domain = Flag,
    doc = "Enables extended dynamic range during inverse transform and residual scaling for high bit depths."
)]
#[wire_transient(
    intra_smoothing_disabled_flag,
    domain = Flag,
    doc = "Disables reference sample smoothing before intra prediction."
)]
#[wire_transient(
    high_precision_offsets_enabled_flag,
    domain = Flag,
    doc = "Enables weighted prediction offsets at the full sample bit depth. Otherwise the decoder scales offsets from eight-bit precision."
)]
#[wire_transient(
    persistent_rice_adaptation_enabled_flag,
    domain = Flag,
    doc = "Enables persistent Golomb-Rice parameter adaptation across coding tree blocks for transform coefficient coding."
)]
#[wire_transient(
    cabac_bypass_alignment_enabled_flag,
    domain = Flag,
    doc = "Aligns the CABAC arithmetic decoder state before decoding bypass-coded coefficient syntax elements."
)]
pub(crate) struct SliceSps {
    /// Signals that multilayer sequence parameters follow the SPS extension selectors.
    #[wire(domain = Flag)]
    pub(super) sps_multilayer_extension_flag: bool,
    #[wire(skip)]
    pub(crate) sps: HevcSps,
    #[wire(skip)]
    pub(crate) poc_lsb_bits: u32,
    #[wire(skip)]
    pub(crate) max_dec_pic_buffering: u8,
    #[wire(skip)]
    pub(crate) pic_size_in_ctbs: u64,
    #[wire(skip)]
    pub(crate) pic_height_in_ctbs: u64,
    /// Enables sample adaptive offset (SAO) filtering and gates per-slice SAO flags in slice headers.
    #[wire(domain = Flag)]
    pub(crate) sample_adaptive_offset_enabled_flag: bool,
    /// Enables temporal motion vector prediction for the sequence and gates slice_temporal_mvp_enabled_flag in non-IDR slices.
    #[wire(domain = Flag)]
    pub(crate) sps_temporal_mvp_enabled_flag: bool,
    #[wire(skip)]
    pub(crate) screen: screen::Sequence,
    #[wire(skip)]
    pub(super) rps: ReferenceSets,
    #[wire(skip)]
    pub(crate) vui: Option<Vui>,
    #[wire(skip)]
    pub(crate) min_cb_log2: u8,
    #[wire(skip)]
    pub(crate) ctb_log2: u8,
    #[wire(skip)]
    pub(crate) min_tb_log2: u8,
    #[wire(skip)]
    pub(crate) max_tb_log2: u8,
    /// Maximum transform tree split depth for inter-coded coding units (0..=ctb_log2 - min_tb_log2).
    #[wire(domain = Numeric)]
    pub(crate) max_transform_hierarchy_depth_inter: u8,
    /// Maximum transform tree split depth for intra-coded coding units (0..=ctb_log2 - min_tb_log2).
    #[wire(domain = Numeric)]
    pub(crate) max_transform_hierarchy_depth_intra: u8,
    /// Enables asymmetric motion partitioning (AMP) for inter prediction blocks.
    #[wire(domain = Flag)]
    pub(crate) amp_enabled_flag: bool,
    /// Enables bilinear strong intra smoothing on 32x32 luma intra prediction reference samples.
    #[wire(domain = Flag)]
    pub(crate) strong_intra_smoothing_enabled_flag: bool,
    /// Enables quantization scaling lists for the sequence and gates sps_scaling_list_data_present_flag.
    #[wire(domain = Flag)]
    pub(crate) scaling_list_enabled_flag: bool,
    #[wire(skip)]
    pub(crate) scaling_lists: Option<ScalingLists>,
    #[wire(skip)]
    pub(crate) pcm: Option<Pcm>,
    #[wire(skip)]
    pub(crate) range: RangeTools,
}

#[derive(WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "7.3.2.11", semantics = "7.4.3.11")]
#[wire_transient(
    rbsp_stop_one_bit,
    domain = Fixed,
    doc = "A one bit marking the end of the RBSP syntax payload."
)]
#[wire_transient(
    rbsp_alignment_zero_bit,
    domain = Reserved,
    doc = "A zero bit after the stop bit used to reach the next byte boundary."
)]
struct ParameterEnd;

fn trailing_bits(b: &mut impl BitCursor) -> wire_codec::WireCodecResult<()> {
    let f = ParameterEnd::F;
    b.try_map_bit(f.rbsp_stop_one_bit, |v| {
        v.then_some(()).ok_or(WireCodecError::InvalidData(
            "expected parameter set rbsp_stop_one_bit",
        ))
    })?;
    if b.has_bits(8) {
        return Err(WireCodecError::InvalidData(
            "unexpected bytes after parameter set rbsp_stop_one_bit",
        ));
    }
    let alignment = (1..8).rev().find(|&n| b.has_bits(n)).unwrap_or(0);
    if alignment != 0 {
        b.try_map_bits(f.rbsp_alignment_zero_bit, alignment as u32, |v| {
            (v == 0).then_some(()).ok_or(WireCodecError::InvalidData(
                "nonzero parameter set alignment bits",
            ))
        })?;
    }
    Ok(())
}

impl SliceSps {
    pub(crate) fn decode_rbsp<C: BitCursor>(b: &mut C) -> HevcCodecResult<Self> {
        Self::decode_with_prefix(b, |_| {})
    }

    /// Only a complete prefix can identify a slot for invalidation on later failure.
    pub(super) fn decode_with_prefix<C: BitCursor>(
        b: &mut C,
        prefix: impl FnOnce(&HevcSps),
    ) -> HevcCodecResult<Self> {
        let sps = HevcSps::decode_rbsp(b)?;
        prefix(&sps);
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
        let max = u32::from(sps.max_sub_layers_minus1().get());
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
        let max_tb_log2 = min_tb_log2
            + ue(
                b,
                f.log2_diff_max_min_luma_transform_block_size,
                ctb_log2.min(5) - min_tb_log2,
            )?;
        let max_transform_hierarchy_depth_inter = ue(
            b,
            f.max_transform_hierarchy_depth_inter,
            ctb_log2 - min_tb_log2,
        )?;
        let max_transform_hierarchy_depth_intra = ue(
            b,
            f.max_transform_hierarchy_depth_intra,
            ctb_log2 - min_tb_log2,
        )?;
        let scaling_list_enabled_flag = b.bit(f.scaling_list_enabled_flag)?;
        let scaling_lists =
            if scaling_list_enabled_flag && b.bit(f.sps_scaling_list_data_present_flag)? {
                Some(scaling_list_data(b)?)
            } else {
                None
            };
        let amp_enabled_flag = b.bit(f.amp_enabled_flag)?;
        let sample_adaptive_offset_enabled_flag = b.bit(f.sample_adaptive_offset_enabled_flag)?;
        let pcm = if b.bit(f.pcm_enabled_flag)? {
            let chroma = !sps.separate_colour_plane_flag
                && sps.chroma_format_idc != HevcChromaFormatIdc::Monochrome;
            let mut depths = [0; 2];
            for (target, (field, depth)) in depths.iter_mut().zip([
                (f.pcm_sample_bit_depth_luma_minus1, Some(sps.bit_depth_luma)),
                (
                    f.pcm_sample_bit_depth_chroma_minus1,
                    chroma.then_some(sps.bit_depth_chroma),
                ),
            ]) {
                *target = b.try_map_bits(field, 4, |v| {
                    if depth.is_some_and(|depth| v >= u64::from(depth.get())) {
                        return Err(WireCodecError::InvalidData(
                            "HEVC PCM sample depth exceeds coded bit depth",
                        ));
                    }
                    Ok(v as u8 + 1)
                })?;
            }
            let max_pcm = ctb_log2.min(5) - 3;
            let min_pcm = ue(b, f.log2_min_pcm_luma_coding_block_size_minus3, max_pcm)?;
            let diff = ue(
                b,
                f.log2_diff_max_min_pcm_luma_coding_block_size,
                max_pcm - min_pcm,
            )?;
            Some(Pcm {
                depths,
                min_log2: 3 + min_pcm as u8,
                max_log2: 3 + (min_pcm + diff) as u8,
                filter_disabled: b.bit(f.pcm_loop_filter_disabled_flag)?,
            })
        } else {
            None
        };
        let rps = ReferenceSets::decode_sps(b, poc_lsb_bits)?;
        let sps_temporal_mvp_enabled_flag = b.bit(f.sps_temporal_mvp_enabled_flag)?;
        let strong_intra_smoothing_enabled_flag = b.bit(f.strong_intra_smoothing_enabled_flag)?;
        let vui = if b.bit(f.vui_parameters_present_flag)? {
            Some(b.scope(f.vui_parameters, |b| Vui::decode(b, max))?)
        } else {
            None
        };
        // Read the extension selector even when profile_idc is unspecified.
        // The range extension precedes any other extension payloads.
        let mut range = RangeTools::default();
        let mut screen = screen::Sequence::default();
        let mut sps_multilayer_extension_flag = false;
        if b.bit(f.sps_extension_present_flag)? {
            let has_range = b.bit(f.sps_range_extension_flag)?;
            sps_multilayer_extension_flag = b.bit(f.sps_multilayer_extension_flag)?;
            let three_d = b.bit(f.sps_3d_extension_flag)?;
            let scc = b.bit(f.sps_scc_extension_flag)?;
            let reserved = b.bits(f.sps_extension_4bits, 4)?;
            if has_range {
                range = b.scope(f.sps_range_extension, |b| -> HevcCodecResult<_> {
                    Ok(RangeTools {
                        skip_rotation: b.bit(f.transform_skip_rotation_enabled_flag)?,
                        skip_context: b.bit(f.transform_skip_context_enabled_flag)?,
                        implicit_rdpcm: b.bit(f.implicit_rdpcm_enabled_flag)?,
                        explicit_rdpcm: b.bit(f.explicit_rdpcm_enabled_flag)?,
                        extended_precision: b.bit(f.extended_precision_processing_flag)?,
                        intra_smoothing_disabled: b.bit(f.intra_smoothing_disabled_flag)?,
                        high_precision_offsets: b.bit(f.high_precision_offsets_enabled_flag)?,
                        persistent_rice: b.bit(f.persistent_rice_adaptation_enabled_flag)?,
                        bypass_alignment: b.bit(f.cabac_bypass_alignment_enabled_flag)?,
                    })
                })?;
            }
            if sps_multilayer_extension_flag {
                // Annex F. The inter-view restriction does not change the
                // reconstruction of the independently coded base view.
                b.scope(f.sps_multilayer_extension, |b| {
                    b.bit(f.inter_view_mv_vert_constraint_flag)
                })?;
            }
            if three_d || reserved != 0 {
                return Err(WireCodecError::InvalidData(
                    "unsupported HEVC SPS extension (3D or reserved)",
                )
                .into());
            }
            if scc {
                screen = b.scope(f.sps_scc_extension, |b| screen::Sequence::read(b, &sps))?;
            }
        }
        b.scope(f.rbsp_trailing_bits, trailing_bits)?;
        Ok(Self {
            sps,
            sps_multilayer_extension_flag,
            min_cb_log2: min_log2 as u8,
            ctb_log2: ctb_log2 as u8,
            min_tb_log2: min_tb_log2 as u8,
            max_tb_log2: max_tb_log2 as u8,
            max_transform_hierarchy_depth_inter: max_transform_hierarchy_depth_inter as u8,
            max_transform_hierarchy_depth_intra: max_transform_hierarchy_depth_intra as u8,
            amp_enabled_flag,
            strong_intra_smoothing_enabled_flag,
            scaling_list_enabled_flag,
            scaling_lists,
            pcm,
            range,
            poc_lsb_bits,
            max_dec_pic_buffering,
            pic_size_in_ctbs: cols * rows,
            pic_height_in_ctbs: rows,
            sample_adaptive_offset_enabled_flag,
            sps_temporal_mvp_enabled_flag,
            screen,
            rps,
            vui,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "7.3.2.3.1", semantics = "7.4.3.3.1")]
#[wire_transient(
    cu_qp_delta_enabled_flag,
    domain = Flag,
    doc = "Enables coding-unit luma QP deltas and gates diff_cu_qp_delta_depth in the PPS."
)]
#[wire_transient(
    diff_cu_qp_delta_depth,
    domain = Numeric,
    doc = "Difference between CTB size and minimum luma quantization group size in quadtree depth levels (0..=3)."
)]
#[wire_transient(
    uniform_spacing_flag,
    domain = Flag,
    doc = "True if tile columns and rows are uniformly spaced. False signals explicit column widths and row heights."
)]
#[wire_scope(
    column,
    doc = "Tile column width entry indexed from zero. The remaining picture width determines the final column."
)]
#[wire_transient(
    column_width_minus1,
    domain = Numeric,
    doc = "Width minus 1 in CTBs of the indexed non-uniform tile column."
)]
#[wire_scope(
    row,
    doc = "Tile row height entry indexed from zero. The remaining picture height determines the final row."
)]
#[wire_transient(
    row_height_minus1,
    domain = Numeric,
    doc = "Height minus 1 in CTBs of the indexed non-uniform tile row."
)]
#[wire_transient(
    deblocking_filter_control_present_flag,
    domain = Flag,
    doc = "True if deblocking filter override and default disable/offset control fields are present in the PPS."
)]
#[wire_transient(
    pps_scaling_list_data_present_flag,
    domain = Flag,
    doc = "True if custom scaling_list_data syntax follows in the PPS to override SPS or default scaling lists."
)]
#[wire_transient(
    pps_extension_present_flag,
    domain = Flag,
    doc = "True if PPS extension selector flags and any enabled extension syntax payloads follow."
)]
#[wire_transient(
    pps_range_extension_flag,
    domain = Flag,
    doc = "True if the pps_range_extension syntax block follows the PPS extension selector flags."
)]
#[wire_scope(
    pps_multilayer_extension,
    syntax = "Annex F.7.3.2.3.4",
    semantics = "Annex F.7.4.3.3.4",
    doc = "Picture-level control of multilayer prediction, reference alignment and colour mapping."
)]
#[wire_transient(
    poc_reset_info_present_flag,
    domain = Flag,
    syntax = "Annex F.7.3.2.3.4",
    semantics = "Annex F.7.4.3.3.4",
    doc = "Signals picture order count reset information in slice segment header extensions."
)]
#[wire_transient(
    pps_infer_scaling_list_flag,
    domain = Flag,
    syntax = "Annex F.7.3.2.3.4",
    semantics = "Annex F.7.4.3.3.4",
    doc = "Indicates that the scaling list is inferred from another layer."
)]
#[wire_transient(
    num_ref_loc_offsets,
    domain = Numeric,
    syntax = "Annex F.7.3.2.3.4",
    semantics = "Annex F.7.4.3.3.4",
    doc = "Number of reference layer location offset parameter sets."
)]
#[wire_transient(
    colour_mapping_enabled_flag,
    domain = Flag,
    syntax = "Annex F.7.3.2.3.4",
    semantics = "Annex F.7.4.3.3.4",
    doc = "Signals a colour mapping table for inter-layer prediction."
)]
#[wire_transient(
    pps_3d_extension_flag,
    domain = Flag,
    doc = "Signals a 3D extension to the picture parameter set."
)]
#[wire_transient(
    pps_scc_extension_flag,
    domain = Flag,
    doc = "Signals a screen content coding extension to the picture parameter set."
)]
#[wire_scope(
    pps_scc_extension,
    syntax = "7.3.2.3.3",
    semantics = "7.4.3.3.3",
    doc = "Picture-level screen content tools, adaptive colour transform offsets and palette initializers."
)]
#[wire_transient(
    pps_extension_4bits,
    domain = Reserved,
    doc = "Four bits reserved for future picture parameter set extensions, set to zero in this edition."
)]
#[wire_scope(
    pps_range_extension,
    doc = "Format range extension parameters for transform skip size, cross-component prediction, chroma QP offset lists, and SAO scaling."
)]
#[wire_transient(
    diff_cu_chroma_qp_offset_depth,
    domain = Numeric,
    doc = "Difference between CTB size and minimum chroma QP offset group size in quadtree depth levels (0..=3)."
)]
#[wire_transient(
    chroma_qp_offset_list_len_minus1,
    domain = Numeric,
    doc = "Number of entries minus 1 (0..=5, yielding 1..=6 pairs) in the PPS chroma QP offset list."
)]
#[wire_scope(
    chroma_offset,
    doc = "Indexed Cb/Cr QP offset pair within the PPS chroma QP offset list."
)]
#[wire_transient(
    cb_qp_offset_list,
    domain = Numeric,
    doc = "Signed Cb QP offset (-12..=12) for the indexed entry in the PPS chroma QP offset list."
)]
#[wire_transient(
    cr_qp_offset_list,
    domain = Numeric,
    doc = "Signed Cr QP offset (-12..=12) for the indexed entry in the PPS chroma QP offset list."
)]
#[wire_transient(
    log2_sao_offset_scale_luma,
    domain = Numeric,
    doc = "Base-2 logarithm (0..=6) of the scaling factor applied to luma SAO sample offsets."
)]
#[wire_transient(
    log2_sao_offset_scale_chroma,
    domain = Numeric,
    doc = "Base-2 logarithm (0..=6) of the scaling factor applied to chroma SAO sample offsets."
)]
#[wire_scope(
    rbsp_trailing_bits,
    doc = "RBSP trailing stop bit and zero-bit padding aligning the PPS to its final byte boundary."
)]
pub(crate) struct SlicePps {
    /// Signals that multilayer picture parameters follow the PPS extension selectors.
    #[wire(domain = Flag)]
    pub(super) pps_multilayer_extension_flag: bool,
    #[wire(skip)]
    pub(crate) screen: screen::Picture,
    #[wire(skip)]
    pub(crate) pps: HevcPps,
    /// True if cabac_init_flag is present in inter slice headers referencing this PPS.
    #[wire(domain = Flag)]
    pub(crate) cabac_init_present_flag: bool,
    /// Default active reference count minus 1 (0..=14, yielding 1..=15 entries) for list 0 when not overridden in a slice.
    #[wire(domain = Numeric)]
    pub(crate) num_ref_idx_l0_default_active_minus1: u8,
    /// Default active reference count minus 1 (0..=14, yielding 1..=15 entries) for list 1 when not overridden in a slice.
    #[wire(domain = Numeric)]
    pub(crate) num_ref_idx_l1_default_active_minus1: u8,
    /// Signed initial luma QP minus 26 (-74..=25) used as the base for slice_qp_delta.
    #[wire(domain = Numeric)]
    pub(crate) init_qp_minus26: i64,
    /// Picture-level signed Cb QP offset (-12..=12) added before any slice-level Cb QP offset.
    #[wire(domain = Numeric)]
    pub(crate) pps_cb_qp_offset: i64,
    /// Picture-level signed Cr QP offset (-12..=12) added before any slice-level Cr QP offset.
    #[wire(domain = Numeric)]
    pub(crate) pps_cr_qp_offset: i64,
    /// True if slice_cb_qp_offset and slice_cr_qp_offset are present in slice headers referencing this PPS.
    #[wire(domain = Flag)]
    pub(crate) pps_slice_chroma_qp_offsets_present_flag: bool,
    /// Enables explicit weighted prediction (pred_weight_table) in P slice headers referencing this PPS.
    #[wire(domain = Flag)]
    pub(crate) weighted_pred_flag: bool,
    /// Enables explicit weighted biprediction (pred_weight_table) in B slice headers referencing this PPS.
    #[wire(domain = Flag)]
    pub(crate) weighted_bipred_flag: bool,
    /// Enables tile partitioning, gating tile grid syntax in the PPS and entry point offsets in slice headers.
    #[wire(domain = Flag)]
    pub(crate) tiles_enabled_flag: bool,
    /// Enables wavefront parallel processing (WPP) and gates entry point offsets in slice headers.
    #[wire(domain = Flag)]
    pub(crate) entropy_coding_sync_enabled_flag: bool,
    /// Number of tile columns minus one, bounded by the picture width in CTBs and the level-specific MaxTileCols.
    #[wire(domain = Numeric)]
    pub(crate) num_tile_columns_minus1: u32,
    /// Number of tile rows minus one, bounded by the picture height in CTBs and the level-specific MaxTileRows.
    #[wire(domain = Numeric)]
    pub(crate) num_tile_rows_minus1: u32,
    /// Permits loop filtering across slice boundaries and gates slice_loop_filter_across_slices_enabled_flag when any loop filter is active.
    #[wire(domain = Flag)]
    pub(crate) pps_loop_filter_across_slices_enabled_flag: bool,
    /// Permits slice headers to signal deblocking_filter_override_flag to change PPS deblocking defaults.
    #[wire(domain = Flag)]
    pub(crate) deblocking_filter_override_enabled_flag: bool,
    /// Disables deblocking by default for pictures using this PPS and omits default PPS beta and tC offsets when true.
    #[wire(domain = Flag)]
    pub(crate) pps_deblocking_filter_disabled_flag: bool,
    /// Enables ref_pic_lists_modification syntax in inter slice headers when more than one current reference picture exists.
    #[wire(domain = Flag)]
    pub(crate) lists_modification_present_flag: bool,
    /// True if slice_segment_header_extension_length and extension bytes are present in slice headers.
    #[wire(domain = Flag)]
    pub(crate) slice_segment_header_extension_present_flag: bool,
    /// Enables residual prediction between luma and chroma components in the PPS range extension.
    #[wire(domain = Flag)]
    pub(crate) cross_component_prediction_enabled_flag: bool,
    /// Enables the PPS range-extension chroma QP offset list and gates cu_chroma_qp_offset_enabled_flag in slice headers.
    #[wire(domain = Flag)]
    pub(crate) chroma_qp_offset_list_enabled_flag: bool,
    /// Enables sign bit hiding for transform coefficient groups.
    #[wire(domain = Flag)]
    pub(crate) sign_data_hiding_enabled_flag: bool,
    /// Restricts intra prediction to use only neighbouring samples from intra-coded blocks.
    #[wire(domain = Flag)]
    pub(crate) constrained_intra_pred_flag: bool,
    /// Enables transform skip coding and gates log2_max_transform_skip_block_size_minus2 in the PPS range extension.
    #[wire(domain = Flag)]
    pub(crate) transform_skip_enabled_flag: bool,
    /// Enables lossless coding units that bypass transform, quantization, and in-loop filters.
    #[wire(domain = Flag)]
    pub(crate) transquant_bypass_enabled_flag: bool,
    /// Enables deblocking and SAO loop filtering across tile boundaries when tiles are enabled.
    #[wire(domain = Flag)]
    pub(crate) loop_filter_across_tiles_enabled_flag: bool,
    /// Half of the default PPS deblocking filter beta offset (-6..=6, representing -12..=12 in steps of 2).
    #[wire(domain = Numeric)]
    pub(crate) pps_beta_offset_div2: i8,
    /// Half of the default PPS deblocking filter tC offset (-6..=6, representing -12..=12 in steps of 2).
    #[wire(domain = Numeric)]
    pub(crate) pps_tc_offset_div2: i8,
    #[wire(skip)]
    pub(crate) cu_qp_delta_depth: Option<u8>,
    #[wire(skip)]
    pub(crate) column_widths: Vec<u64>,
    #[wire(skip)]
    pub(crate) row_heights: Vec<u64>,
    #[wire(skip)]
    pub(crate) scaling_lists: Option<ScalingLists>,
    /// Base-2 logarithm minus 2 (0..=4) of the parallel merge estimation region size (4..=64 luma samples).
    #[wire(domain = Numeric)]
    pub(crate) log2_parallel_merge_level_minus2: u8,
    /// Base-2 logarithm minus 2 (0..=3) of the maximum transform-skip block size (4..=32 samples) in the PPS range extension.
    #[wire(domain = Numeric)]
    pub(crate) log2_max_transform_skip_block_size_minus2: u8,
    #[wire(skip)]
    pub(crate) sao_scale: [u8; 2],
    #[wire(skip)]
    pub(crate) chroma_depth: u8,
    #[wire(skip)]
    pub(crate) chroma_offsets: Vec<[i8; 2]>,
}

impl SlicePps {
    /// (7-40) Current-picture prediction uses unfiltered samples. When
    /// loop filters can change them, the standard counts both versions.
    pub(crate) fn two_versions(&self, sps: &SliceSps) -> bool {
        self.screen.current
            && (sps.sample_adaptive_offset_enabled_flag
                || !self.pps_deblocking_filter_disabled_flag
                || self.deblocking_filter_override_enabled_flag)
    }

    /// H.265 §7.3.2.3.1. The PPS can arrive before its SPS, so use the
    /// widest supported bounds for values depending on bit depth or CTB size.
    pub(crate) fn decode_rbsp<C: BitCursor>(b: &mut C) -> HevcCodecResult<Self> {
        Self::decode_with_prefix(b, |_| {})
    }

    pub(super) fn decode_with_prefix<C: BitCursor>(
        b: &mut C,
        prefix: impl FnOnce(&HevcPps),
    ) -> HevcCodecResult<Self> {
        let f = Self::F;
        let pps = HevcPps::decode_rbsp(b)?;
        prefix(&pps);
        let mut out = Self {
            pps,
            ..Self::default()
        };
        out.sign_data_hiding_enabled_flag = b.bit(f.sign_data_hiding_enabled_flag)?;
        out.cabac_init_present_flag = b.bit(f.cabac_init_present_flag)?;
        out.num_ref_idx_l0_default_active_minus1 =
            ue(b, f.num_ref_idx_l0_default_active_minus1, 14)? as u8;
        out.num_ref_idx_l1_default_active_minus1 =
            ue(b, f.num_ref_idx_l1_default_active_minus1, 14)? as u8;
        out.init_qp_minus26 = se(b, f.init_qp_minus26, -74, 25)?;
        out.constrained_intra_pred_flag = b.bit(f.constrained_intra_pred_flag)?;
        out.transform_skip_enabled_flag = b.bit(f.transform_skip_enabled_flag)?;
        if b.bit(f.cu_qp_delta_enabled_flag)? {
            out.cu_qp_delta_depth = Some(ue(b, f.diff_cu_qp_delta_depth, 3)? as u8);
        }
        out.pps_cb_qp_offset = se(b, f.pps_cb_qp_offset, -12, 12)?;
        out.pps_cr_qp_offset = se(b, f.pps_cr_qp_offset, -12, 12)?;
        out.pps_slice_chroma_qp_offsets_present_flag =
            b.bit(f.pps_slice_chroma_qp_offsets_present_flag)?;
        out.weighted_pred_flag = b.bit(f.weighted_pred_flag)?;
        out.weighted_bipred_flag = b.bit(f.weighted_bipred_flag)?;
        out.transquant_bypass_enabled_flag = b.bit(f.transquant_bypass_enabled_flag)?;
        out.tiles_enabled_flag = b.bit(f.tiles_enabled_flag)?;
        out.entropy_coding_sync_enabled_flag = b.bit(f.entropy_coding_sync_enabled_flag)?;
        if out.tiles_enabled_flag {
            // Table A.8 limits through level 6.3.
            out.num_tile_columns_minus1 = ue(b, f.num_tile_columns_minus1, 19)? as u32;
            out.num_tile_rows_minus1 = ue(b, f.num_tile_rows_minus1, 21)? as u32;
            if !b.bit(f.uniform_spacing_flag)? {
                for i in 0..out.num_tile_columns_minus1 {
                    let size = b.scope_indexed(f.column, i, |b| {
                        ue(b, f.column_width_minus1, u64::from(u32::MAX))
                    })?;
                    out.column_widths.push(size + 1);
                }
                for i in 0..out.num_tile_rows_minus1 {
                    let size = b.scope_indexed(f.row, i, |b| {
                        ue(b, f.row_height_minus1, u64::from(u32::MAX))
                    })?;
                    out.row_heights.push(size + 1);
                }
            }
            out.loop_filter_across_tiles_enabled_flag =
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
                out.pps_beta_offset_div2 = se(b, f.pps_beta_offset_div2, -6, 6)? as i8;
                out.pps_tc_offset_div2 = se(b, f.pps_tc_offset_div2, -6, 6)? as i8;
            }
        }
        if b.bit(f.pps_scaling_list_data_present_flag)? {
            out.scaling_lists = Some(scaling_list_data(b)?);
        }
        out.lists_modification_present_flag = b.bit(f.lists_modification_present_flag)?;
        out.log2_parallel_merge_level_minus2 = ue(b, f.log2_parallel_merge_level_minus2, 4)? as u8;
        out.slice_segment_header_extension_present_flag =
            b.bit(f.slice_segment_header_extension_present_flag)?;
        if b.bit(f.pps_extension_present_flag)? {
            let range = b.bit(f.pps_range_extension_flag)?;
            out.pps_multilayer_extension_flag = b.bit(f.pps_multilayer_extension_flag)?;
            let three_d = b.bit(f.pps_3d_extension_flag)?;
            let scc = b.bit(f.pps_scc_extension_flag)?;
            let reserved = b.bits(f.pps_extension_4bits, 4)?;
            if range {
                b.scope(f.pps_range_extension, |b| out.range_extension(b))?;
            }
            if out.pps_multilayer_extension_flag {
                b.scope(f.pps_multilayer_extension, Self::base_layer_extension)?;
            }
            if three_d || reserved != 0 {
                return Err(WireCodecError::InvalidData(
                    "unsupported HEVC PPS extension (3D or reserved)",
                )
                .into());
            }
            if scc {
                out.screen = b.scope(f.pps_scc_extension, screen::Picture::read)?;
            }
        }
        b.scope(f.rbsp_trailing_bits, trailing_bits)?;
        Ok(out)
    }

    /// Annex F. Only the self-contained layer-zero subset is supported.
    /// Reject tools at the selecting field, before any dependent syntax.
    fn base_layer_extension(b: &mut impl BitCursor) -> wire_codec::WireCodecResult<()> {
        let f = Self::F;
        b.try_map_bit(f.poc_reset_info_present_flag, |set| {
            (!set)
                .then_some(())
                .ok_or(WireCodecError::InvalidData("unsupported HEVC POC reset"))
        })?;
        b.try_map_bit(f.pps_infer_scaling_list_flag, |set| {
            (!set).then_some(()).ok_or(WireCodecError::InvalidData(
                "unsupported HEVC inter-layer scaling lists",
            ))
        })?;
        ue(b, f.num_ref_loc_offsets, 0)?;
        b.try_map_bit(f.colour_mapping_enabled_flag, |set| {
            (!set).then_some(()).ok_or(WireCodecError::InvalidData(
                "unsupported HEVC inter-layer colour mapping",
            ))
        })
    }

    fn range_extension(&mut self, b: &mut impl BitCursor) -> HevcCodecResult<()> {
        let f = Self::F;
        if self.transform_skip_enabled_flag {
            self.log2_max_transform_skip_block_size_minus2 =
                ue(b, f.log2_max_transform_skip_block_size_minus2, 3)? as u8;
        }
        self.cross_component_prediction_enabled_flag =
            b.bit(f.cross_component_prediction_enabled_flag)?;
        self.chroma_qp_offset_list_enabled_flag = b.bit(f.chroma_qp_offset_list_enabled_flag)?;
        if self.chroma_qp_offset_list_enabled_flag {
            self.chroma_depth = ue(b, f.diff_cu_chroma_qp_offset_depth, 3)? as u8;
            let last = ue(b, f.chroma_qp_offset_list_len_minus1, 5)? as u32;
            for i in 0..=last {
                b.scope_indexed(f.chroma_offset, i, |b| -> HevcCodecResult<()> {
                    self.chroma_offsets.push([
                        se(b, f.cb_qp_offset_list, -12, 12)? as i8,
                        se(b, f.cr_qp_offset_list, -12, 12)? as i8,
                    ]);
                    Ok(())
                })?;
            }
        }
        self.sao_scale = [
            ue(b, f.log2_sao_offset_scale_luma, 6)? as u8,
            ue(b, f.log2_sao_offset_scale_chroma, 6)? as u8,
        ];
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use wire_codec::{
        BitPos, BitWrite, ByteReader, InspectReport, MsbBitWriter, NodeStatus, RbspBitReader,
        WireEncode, WireInspect, inspect_rbsp,
    };

    use super::*;
    use crate::{
        nalu::{HevcNalUnit, HevcNaluHeader, HevcNaluType},
        ptl::HevcRbspProfileTierLevel,
    };

    fn check_parameter_wire<T>(raw: Bytes) -> InspectReport<T, HevcCodecError>
    where
        T: WireInspect<Error = HevcCodecError> + PartialEq + std::fmt::Debug,
    {
        let mut reader = ByteReader::new(raw.clone());
        let plain = T::decode_wire(&mut reader);
        let (report, suffix) = T::inspect_prefix(raw.clone());
        // An incomplete fixed-size header commits nothing. After that the
        // bounded RBSP owns the rest of the NAL even on a field error.
        let committed = if raw.len() < HevcNaluHeader::LEN {
            0
        } else {
            raw.len()
        };
        assert_eq!(raw.len() - reader.remaining(), committed);
        assert_eq!(suffix, reader.into_inner());
        match (&plain, &report.parsed) {
            (Ok(value), Ok(traced)) => {
                assert_eq!(value, traced);
                assert!(report.tree.diagnostics.is_empty());
            }
            (Err(error), Err(traced)) => {
                assert_eq!(
                    std::mem::discriminant(error),
                    std::mem::discriminant(traced)
                );
                assert_eq!(error.to_string(), traced.to_string());
                let diagnostic = &report.tree.diagnostics[0];
                assert!(diagnostic.span.end <= BitPos::from_byte(raw.len()));
                assert_ne!(
                    report.tree.get(diagnostic.node_id).unwrap().status,
                    NodeStatus::Ok
                );
            }
            _ => panic!(
                "{} bytes: plain {plain:?}, traced {:?}",
                raw.len(),
                report.parsed
            ),
        }
        report
    }

    fn check_truncated_prefixes<T>(raw: &Bytes)
    where
        T: WireInspect<Error = HevcCodecError> + PartialEq + std::fmt::Debug,
    {
        for end in 0..raw.len() {
            let report = check_parameter_wire::<T>(raw.slice(..end));
            assert!(report.parsed.is_err(), "prefix of {end} bytes");
            assert_eq!(report.tree.root().unwrap().status, NodeStatus::Truncated);
            assert_eq!(report.tree.diagnostics[0].span.end, BitPos::from_byte(end));
        }
    }

    #[test]
    fn sps_wire_requires_complete_syntax_even_after_the_configuration_prefix() {
        let sps = HevcSps::minimal_main(
            640.try_into().unwrap(),
            360.try_into().unwrap(),
            Default::default(),
        );
        let mut nalu = sps.to_nalu();
        let raw = nalu.encode_to_bytes().unwrap();
        let full = check_parameter_wire::<HevcSps>(raw.clone());
        assert_eq!(full.parsed.unwrap(), sps);
        assert!(
            full.tree
                .find_by_path("sps_rbsp.rbsp_trailing_bits.rbsp_stop_one_bit")
                .is_some()
        );
        nalu.payload.truncate(nalu.payload.len() - 1);
        assert_eq!(HevcSps::from_nalu(&nalu).unwrap(), sps);
        assert!(HevcSps::from_complete_ebsp(&nalu.payload).is_err());
        check_truncated_prefixes::<HevcSps>(&raw);
    }

    #[test]
    fn pps_wire_checks_extensions_while_the_nal_envelope_preserves_unknown_tools() {
        for extensions in [0x80, 0xc0, 0xa0] {
            let nalu = HevcNalUnit::new(
                HevcNaluHeader::new(HevcNaluType::PpsNut),
                extended_pps(1, extensions, 1).into(),
            );
            let summary = HevcPps::from_nalu(&nalu).unwrap();
            let raw = nalu.encode_to_bytes().unwrap();
            let report = check_parameter_wire::<HevcPps>(raw.clone());
            let envelope = HevcNalUnit::inspect_bytes(raw.clone());
            assert_eq!(envelope.parsed.unwrap(), nalu);
            let end = report
                .tree
                .find_by_path("pps_rbsp.rbsp_trailing_bits.rbsp_stop_one_bit");
            if extensions == 0x80 {
                assert_eq!(report.parsed.unwrap(), summary);
                assert!(end.is_some());
                assert!(envelope.tree.diagnostics.is_empty());
                check_truncated_prefixes::<HevcPps>(&raw);
            } else {
                assert!(report.parsed.is_err());
                assert!(end.is_none());
                assert!(
                    report
                        .tree
                        .find_by_path("pps_rbsp.pps_range_extension.log2_sao_offset_scale_chroma")
                        .is_some()
                );
                assert_eq!(report.tree.root().unwrap().status, NodeStatus::Invalid);
                assert_eq!(
                    report.tree.diagnostics[0].span,
                    envelope.tree.diagnostics[0].span
                );
                assert_eq!(
                    report.tree.diagnostics[0].message,
                    envelope.tree.diagnostics[0].message
                );
                if extensions == 0xc0 {
                    let field = report
                        .tree
                        .find_by_path(
                            "pps_rbsp.pps_multilayer_extension.poc_reset_info_present_flag",
                        )
                        .unwrap();
                    assert_eq!(report.tree.diagnostics[0].node_id, field.id);
                    assert_eq!(report.tree.diagnostics[0].span, field.span);
                }
            }
        }
    }

    fn write_scaling_list(w: &mut MsbBitWriter) {
        // 16 explicit deltas in the first matrix and 64 plus DC in the last.
        // The 18 intervening matrices use the default predictor.
        w.write_bit(true);
        for i in 0..16 {
            // The modulo-256 update may wrap but cannot produce zero.
            w.write_se(if i == 7 { -2 } else { -1 }).unwrap();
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
    fn inter_scaling_lists_can_inherit_an_intra_default() {
        // The 8×8 inter matrices 3 and 4 copy matrix 1 and matrix 3.
        // At 32×32 matrix 3 copies matrix 0 using a delta of one.
        let raw = [0x55, 0x55, 0x4c, 0x95, 0x55, 0x48];
        let plain = scaling_list_data(&mut RbspBitReader::new(&raw)).unwrap();
        let report = inspect_rbsp(HevcPps::F.pps_rbsp, &raw, |b| scaling_list_data(b));
        assert_eq!(report.parsed.unwrap(), plain);
        assert_eq!(plain[1][3], plain[1][1]);
        assert_eq!(plain[1][4], plain[1][1]);
        assert_eq!(plain[1][3].coefficients[63], 115);
        assert_eq!(plain[1][5].coefficients[63], 91);
        assert_eq!(plain[3][3], plain[3][0]);
        let delta = report
            .tree
            .find_by_path("scaling_list_data.size[1].matrix[3].scaling_list_pred_matrix_id_delta")
            .unwrap();
        assert_eq!(delta.value, wire_codec::SyntaxValue::UInt(2));
        assert_eq!(delta.span.start, wire_codec::BitPos::new(2, 3));
        assert_eq!(
            report.tree.node_at_bit(delta.span.start),
            wire_codec::BitHit::Node(delta.id)
        );
    }

    #[test]
    fn a_scaling_list_cannot_wrap_through_zero() {
        let mut w = MsbBitWriter::new();
        w.write_bit(true);
        for _ in 0..8 {
            w.write_se(-1).unwrap();
        }
        let raw = w.into_ebsp_bytes();
        let plain = scaling_list_data(&mut RbspBitReader::new(&raw)).unwrap_err();
        let report = inspect_rbsp(HevcPps::F.pps_rbsp, &raw, |b| scaling_list_data(b));
        for error in [plain, report.parsed.unwrap_err()] {
            assert!(matches!(
                error,
                HevcCodecError::Wire(WireCodecError::InvalidData(
                    "zero HEVC scaling list coefficient"
                ))
            ));
        }
        let node = report
            .tree
            .find_by_path(
                "scaling_list_data.size[0].matrix[0].coefficient[7].scaling_list_delta_coef",
            )
            .unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(report.tree.diagnostics[0].node_id, node.id);
    }

    #[test]
    fn sps_scaling_pcm_and_reference_flags_stay_aligned() {
        let mut w = MsbBitWriter::new();
        w.write_bits(8, 1).unwrap(); // VPS 0, one sub-layer, temporal ID nesting
        HevcRbspProfileTierLevel::default().write_rbsp(&mut w);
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
        assert_eq!((plain.min_cb_log2, plain.ctb_log2), (3, 6));
        assert_eq!((plain.min_tb_log2, plain.max_tb_log2), (2, 5));
        assert!(plain.strong_intra_smoothing_enabled_flag);
        let pcm = plain.pcm.unwrap();
        assert_eq!((pcm.depths, pcm.min_log2, pcm.max_log2), ([8, 8], 3, 5));
        assert!(pcm.filter_disabled);
        let lists = plain.scaling_lists.unwrap();
        let first = lists[0][0].coefficients;
        assert_eq!((first[0], first[7], first[15]), (7, 255, 247));
        assert_eq!(lists[1][2], ScalingMatrix::inferred(1, 2));
        assert_eq!(lists[3][3].dc, 16);
        assert_eq!(lists[3][3].coefficients, [16; 64]);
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
        assert_eq!(plain.column_widths, [3]);
        assert_eq!(plain.row_heights, [4]);
        assert_eq!(plain.cu_qp_delta_depth, Some(1));
        assert_eq!(plain.chroma_offsets, [[-12, 12], [1, -1]]);
        assert_eq!(
            (plain.pps_beta_offset_div2, plain.pps_tc_offset_div2),
            (-1, 2)
        );
        assert_eq!(plain.log2_max_transform_skip_block_size_minus2, 1);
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
        let raw = extended_pps(1, 0xc0, 1); // truncated multilayer extension after range tools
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
    fn embedded_base_parameter_extensions_have_physical_field_positions() {
        use wire_codec::{BitHit, BitPos, SyntaxValue};

        // HM 20 SHVC, intra_2x. trace_headers counts 203 bits up to the
        // SPS flag, including the NAL header but excluding four escapes.
        let sps = &[
            1, 1, 0x60, 0, 0, 3, 0, 0, 3, 0, 0, 3, 0, 0, 3, 0, 0x78, 0xa0, 0x20, 0x83, 0x16, 0x5f,
            0x92, 0x46, 0xd9, 0xed, 0xa8, 8,
        ];
        let plain = SliceSps::decode_rbsp(&mut RbspBitReader::new(sps)).unwrap();
        let report = inspect_rbsp(HevcSps::F.sps_rbsp, sps, |b| SliceSps::decode_rbsp(b));
        assert_eq!(report.parsed.unwrap(), plain);
        assert!(plain.sps_multilayer_extension_flag);
        let flag = report
            .tree
            .find_by_path("sps_multilayer_extension.inter_view_mv_vert_constraint_flag")
            .unwrap();
        assert_eq!(flag.span.start, BitPos::new(27, 3));
        assert_eq!(flag.span.end, BitPos::new(27, 4));
        assert_eq!(flag.value, SyntaxValue::Bool(false));
        assert_eq!(
            report.tree.node_at_bit(flag.span.start),
            BitHit::Node(flag.id)
        );

        let pps = [0xc5, 0xf5, 0x81, 0x15, 0, 0xa0];
        let plain = SlicePps::decode_rbsp(&mut RbspBitReader::new(&pps)).unwrap();
        let inspect =
            |raw: &[u8]| inspect_rbsp(HevcPps::F.pps_rbsp, raw, |b| SlicePps::decode_rbsp(b));
        let report = inspect(&pps);
        assert_eq!(report.parsed.unwrap(), plain);
        assert!(plain.pps_multilayer_extension_flag);
        for (field, byte, bit, value) in [
            (
                "poc_reset_info_present_flag",
                4,
                6,
                SyntaxValue::Bool(false),
            ),
            (
                "pps_infer_scaling_list_flag",
                4,
                7,
                SyntaxValue::Bool(false),
            ),
            ("num_ref_loc_offsets", 5, 0, SyntaxValue::UInt(0)),
            (
                "colour_mapping_enabled_flag",
                5,
                1,
                SyntaxValue::Bool(false),
            ),
        ] {
            let path = format!("pps_multilayer_extension.{field}");
            let node = report.tree.find_by_path(&path).unwrap();
            assert_eq!(node.span.start, BitPos::new(byte, bit));
            assert_eq!(node.value, value);
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );

            let mut invalid = pps;
            invalid[byte as usize] ^= 0x80 >> bit;
            if field == "num_ref_loc_offsets" {
                invalid[5] = 0x48; // ue(v) = 1
            }
            let plain = SlicePps::decode_rbsp(&mut RbspBitReader::new(&invalid)).unwrap_err();
            let traced = inspect(&invalid);
            for error in [plain, traced.parsed.unwrap_err()] {
                assert!(matches!(
                    error,
                    HevcCodecError::Wire(
                        WireCodecError::InvalidData(_) | WireCodecError::Malformed(_)
                    )
                ));
            }
            let bad = traced.tree.find_by_path(&path).unwrap();
            assert_eq!(bad.status, NodeStatus::Invalid);
            assert_eq!(traced.tree.diagnostics[0].node_id, bad.id);
        }
        for len in 0..pps.len() {
            let truncated = &pps[..len];
            let plain = SlicePps::decode_rbsp(&mut RbspBitReader::new(truncated)).unwrap_err();
            let traced = inspect(truncated);
            for error in [plain, traced.parsed.unwrap_err()] {
                assert!(matches!(
                    error,
                    HevcCodecError::Wire(WireCodecError::UnexpectedEof { .. })
                ));
            }
            if len == 5 {
                assert_eq!(
                    traced
                        .tree
                        .find_by_path("pps_multilayer_extension.num_ref_loc_offsets")
                        .unwrap()
                        .status,
                    NodeStatus::Truncated
                );
            }
        }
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
