//! The frame header (section 5.9, `uncompressed_header`): the frame's type, size, references and every
//! frame-level choice of coding tools, with what the specification derives from them.

use super::syntax::{Grain, Syntax};
use crate::decode::Av1Error;
use crate::decode::consts::*;
use crate::decode::refs::RefSlot;
use crate::decode::sequence::SequenceHeader;
use crate::decode::tables::{
    REF_FRAME_LIST, REMAP_LR_TYPE, SEGMENTATION_FEATURE_BITS, SEGMENTATION_FEATURE_MAX,
    SEGMENTATION_FEATURE_SIGNED,
};
use crate::frame::{Av1FrameAction, Av1FrameContext, Av1FrameHeaderPrefix, Av1FrameType};
use crate::obu::{Av1ObuHeader, Av1ObuType, trailing_bits};
use wire_codec::{BitCursor, ByteCursor};

/// Segmentation's per-segment features (`FeatureEnabled`, `FeatureData`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SegmentFeatures {
    pub enabled: [[bool; SEG_LVL_MAX]; MAX_SEGMENTS],
    pub data: [[i32; SEG_LVL_MAX]; MAX_SEGMENTS],
}

/// Film grain parameters (section 5.9.30).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilmGrainParams {
    pub apply_grain: bool,
    pub grain_seed: u32,
    pub update_grain: bool,
    pub num_y_points: usize,
    pub point_y_value: [u8; 16],
    pub point_y_scaling: [u8; 16],
    pub chroma_scaling_from_luma: bool,
    pub num_cb_points: usize,
    pub point_cb_value: [u8; 16],
    pub point_cb_scaling: [u8; 16],
    pub num_cr_points: usize,
    pub point_cr_value: [u8; 16],
    pub point_cr_scaling: [u8; 16],
    pub grain_scaling_minus_8: u8,
    pub ar_coeff_lag: usize,
    pub ar_coeffs_y_plus_128: [u8; 24],
    pub ar_coeffs_cb_plus_128: [u8; 25],
    pub ar_coeffs_cr_plus_128: [u8; 25],
    pub ar_coeff_shift_minus_6: u8,
    pub grain_scale_shift: u8,
    pub cb_mult: u8,
    pub cb_luma_mult: u8,
    pub cb_offset: u16,
    pub cr_mult: u8,
    pub cr_luma_mult: u8,
    pub cr_offset: u16,
    pub overlap_flag: bool,
    pub clip_to_restricted_range: bool,
}

/// The tiles a frame is split into (section 5.9.15).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TileInfo {
    pub cols: usize,
    pub rows: usize,
    pub cols_log2: u32,
    pub rows_log2: u32,
    pub mi_col_starts: Vec<usize>,
    pub mi_row_starts: Vec<usize>,
    pub context_update_tile_id: usize,
    pub tile_size_bytes: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FrameHeader {
    pub show_existing_frame: bool,
    pub frame_to_show_map_idx: usize,
    pub frame_type: u8,
    pub frame_is_intra: bool,
    pub show_frame: bool,
    pub showable_frame: bool,
    pub error_resilient_mode: bool,
    pub disable_cdf_update: bool,
    pub allow_screen_content_tools: bool,
    pub force_integer_mv: bool,
    pub current_frame_id: u32,
    pub valid_slots: [bool; NUM_REF_FRAMES],
    pub frame_size_override_flag: bool,
    pub order_hint: u32,
    pub primary_ref_frame: u8,
    pub refresh_frame_flags: u8,
    pub frame_width: u32,
    pub frame_height: u32,
    pub upscaled_width: u32,
    pub render_width: u32,
    pub render_height: u32,
    pub use_superres: bool,
    pub superres_denom: u32,
    pub mi_cols: usize,
    pub mi_rows: usize,
    pub allow_intrabc: bool,
    pub ref_frame_idx: [usize; REFS_PER_FRAME],
    pub allow_high_precision_mv: bool,
    pub interpolation_filter: u8,
    pub is_motion_mode_switchable: bool,
    pub use_ref_frame_mvs: bool,
    /// Indexed by reference frame (LAST_FRAME..ALTREF_FRAME); 0 for intra.
    pub order_hints: [u32; 8],
    pub ref_frame_sign_bias: [bool; 8],
    pub disable_frame_end_update_cdf: bool,
    pub tile: TileInfo,
    pub base_q_idx: i32,
    pub delta_q_y_dc: i32,
    pub delta_q_u_dc: i32,
    pub delta_q_u_ac: i32,
    pub delta_q_v_dc: i32,
    pub delta_q_v_ac: i32,
    pub using_qmatrix: bool,
    pub qm_y: u8,
    pub qm_u: u8,
    pub qm_v: u8,
    pub segmentation_enabled: bool,
    pub segmentation_update_map: bool,
    pub segmentation_temporal_update: bool,
    pub seg: SegmentFeatures,
    pub seg_id_pre_skip: bool,
    pub last_active_seg_id: u8,
    pub delta_q_present: bool,
    pub delta_q_res: u32,
    pub delta_lf_present: bool,
    pub delta_lf_res: u32,
    pub delta_lf_multi: bool,
    pub coded_lossless: bool,
    pub all_lossless: bool,
    pub lossless_array: [bool; MAX_SEGMENTS],
    pub seg_qm_level: [[u8; MAX_SEGMENTS]; 3],
    pub loop_filter_level: [i32; 4],
    pub loop_filter_sharpness: i32,
    pub loop_filter_delta_enabled: bool,
    pub loop_filter_ref_deltas: [i32; 8],
    pub loop_filter_mode_deltas: [i32; 2],
    pub cdef_damping: i32,
    pub cdef_bits: u32,
    pub cdef_y_pri_strength: [i32; 8],
    pub cdef_y_sec_strength: [i32; 8],
    pub cdef_uv_pri_strength: [i32; 8],
    pub cdef_uv_sec_strength: [i32; 8],
    pub frame_restoration_type: [u8; 3],
    pub loop_restoration_size: [usize; 3],
    pub uses_lr: bool,
    pub tx_mode: u8,
    pub reference_select: bool,
    pub skip_mode_present: bool,
    pub skip_mode_frame: [i8; 2],
    pub allow_warped_motion: bool,
    pub reduced_tx_set: bool,
    pub gm_type: [u8; 8],
    pub gm_params: [[i32; 6]; 8],
    pub prev_gm_params: [[i32; 6]; 8],
    pub film_grain: FilmGrainParams,
    /// Whether the frame starts afresh rather than from its primary reference frame's state.
    pub past_independence: bool,
}

pub fn default_gm_params() -> [[i32; 6]; 8] {
    [[
        0,
        0,
        1 << WARPEDMODEL_PREC_BITS,
        0,
        0,
        1 << WARPEDMODEL_PREC_BITS,
    ]; 8]
}

pub const DEFAULT_LF_REF_DELTAS: [i32; 8] = [1, 0, 0, 0, -1, 0, -1, -1];

impl FrameHeader {
    /// `get_relative_dist`: how far order hint a is after b, allowing for wrapping.
    pub fn relative_dist(seq: &SequenceHeader, a: u32, b: u32) -> i32 {
        if seq.tools.order_hint_bits == 0 {
            return 0;
        }
        let bits = seq.tools.order_hint_bits;
        let diff = a as i32 - b as i32;
        let m = 1i32 << (bits - 1);
        (diff & (m - 1)) - (diff & m)
    }

    /// `get_qindex`: the quantizer index for a segment, ignoring (or with) the block's delta.
    pub fn qindex(&self, ignore_delta_q: bool, segment_id: usize, current_q_index: i32) -> i32 {
        if self.segmentation_enabled && self.seg.enabled[segment_id][SEG_LVL_ALT_Q] {
            let data = self.seg.data[segment_id][SEG_LVL_ALT_Q];
            let mut q = self.base_q_idx + data;
            if !ignore_delta_q && self.delta_q_present {
                q = current_q_index + data;
            }
            return q.clamp(0, 255);
        }
        if !ignore_delta_q && self.delta_q_present {
            current_q_index
        } else {
            self.base_q_idx
        }
    }

    pub fn seg_feature_active(&self, segment_id: usize, feature: usize) -> bool {
        self.segmentation_enabled && self.seg.enabled[segment_id][feature]
    }

    /// Continue the same unaligned prefix used by low-cost indexing. The
    /// prefix and the remainder share one speculative, bounded bit cursor.
    pub(super) fn parse(
        c: &mut impl ByteCursor,
        seq: &SequenceHeader,
        refs: &[RefSlot; 8],
        obu: Av1ObuHeader,
    ) -> Result<Self, Av1Error> {
        // 32 operating points, 64 rows/columns, 7 motion models and the
        // bounded film grain tables fit in this window even at maximal widths.
        let header = c.msb_prefix::<2048, _, _, Av1Error, _>(Syntax::F.frame_header, |r| {
            let prefix = Av1FrameHeaderPrefix::decode_bits(r, Av1FrameContext::new(seq, obu))?;
            let header = parse_header(r, seq, refs, prefix.action)?;
            if !header.show_existing_frame {
                if obu.obu_type == Av1ObuType::Frame {
                    byte_alignment(r)?;
                } else {
                    trailing_bits(r, Av1FrameHeaderPrefix::F.trailing_one_bit)?;
                }
            }
            Ok(header)
        })?;
        if obu.obu_type != Av1ObuType::Frame {
            Av1FrameHeaderPrefix::trailing_bytes(c)?;
        }
        Ok(header)
    }
}

pub(super) fn byte_alignment(r: &mut impl BitCursor) -> Result<(), Av1Error> {
    let mut index = 0;
    while !r.is_byte_aligned() {
        r.scope_indexed(Syntax::F.alignment, index, |r| {
            r.try_map_bit(Syntax::F.zero_bit, |set| {
                if set {
                    Err(Av1Error::Corrupt("nonzero frame alignment bit"))
                } else {
                    Ok(())
                }
            })
        })?;
        index += 1;
    }
    Ok(())
}

fn parse_header(
    r: &mut impl BitCursor,
    seq: &SequenceHeader,
    refs: &[RefSlot; 8],
    action: Av1FrameAction,
) -> Result<FrameHeader, Av1Error> {
    let mut h = match action {
        Av1FrameAction::ShowExisting {
            slot,
            display_frame_id,
        } => {
            let index = usize::from(slot);
            let reference = &refs[index];
            let f = Av1FrameHeaderPrefix::F;
            if display_frame_id.is_some_and(|id| u32::from(id) != reference.frame_id) {
                return Err(r.field_error(
                    f.display_frame_id,
                    Av1Error::Corrupt("display frame ID differs from its slot"),
                ));
            }
            if !reference.valid {
                return Err(r.field_error(
                    f.frame_to_show_map_idx,
                    Av1Error::Corrupt("it shows a frame that was never decoded"),
                ));
            }
            if !reference.showable {
                return Err(r.field_error(
                    f.frame_to_show_map_idx,
                    Av1Error::Corrupt("the reference frame cannot be shown again"),
                ));
            }
            return Ok(FrameHeader {
                show_existing_frame: true,
                frame_to_show_map_idx: index,
                frame_type: reference.frame_type,
                refresh_frame_flags: if reference.frame_type == KEY_FRAME {
                    0xff
                } else {
                    0
                },
                film_grain: reference.film_grain.clone(),
                ..Default::default()
            });
        }
        Av1FrameAction::Coded {
            kind,
            show_frame,
            showable_frame,
            error_resilient_mode,
            disable_cdf_update,
            allow_screen_content_tools,
            force_integer_mv,
            frame_size_override_flag,
            primary_ref_frame,
            current_frame_id,
            order_hint,
            refresh_frame_flags,
            ..
        } => FrameHeader {
            frame_type: match kind {
                Av1FrameType::Key => KEY_FRAME,
                Av1FrameType::Inter => INTER_FRAME,
                Av1FrameType::IntraOnly => INTRA_ONLY_FRAME,
                Av1FrameType::Switch => SWITCH_FRAME,
            },
            frame_is_intra: matches!(kind, Av1FrameType::Key | Av1FrameType::IntraOnly),
            show_frame,
            showable_frame,
            error_resilient_mode,
            disable_cdf_update,
            allow_screen_content_tools,
            force_integer_mv,
            frame_size_override_flag,
            primary_ref_frame: primary_ref_frame.unwrap_or(PRIMARY_REF_NONE),
            current_frame_id: u32::from(current_frame_id.unwrap_or_default()),
            order_hint: u32::from(order_hint.unwrap_or_default()),
            refresh_frame_flags,
            ..Default::default()
        },
    };
    let ref_order_hint: [u32; 8] = std::array::from_fn(|i| refs[i].order_hint);
    let ref_valid = std::array::from_fn(|i| {
        let slot = &refs[i];
        slot.valid
            && action.retains_reference(
                seq,
                i,
                Some(slot.frame_id as u16),
                Some(slot.order_hint as u8),
            )
    });

    h.valid_slots = ref_valid;
    if h.frame_is_intra {
        r.scope(Syntax::F.frame_size, |r| frame_size(r, seq, &mut h))?;
        r.scope(Syntax::F.render_size, |r| render_size(r, &mut h))?;
        if h.allow_screen_content_tools && h.upscaled_width == h.frame_width {
            h.allow_intrabc = r.bit(Syntax::F.allow_intrabc)?;
        }
    } else {
        let mut short_signaling = false;
        if seq.tools.order_hint_bits != 0 {
            short_signaling = r.bit(Syntax::F.frame_refs_short_signaling)?;
            if short_signaling {
                let last = r.u32_bits(Syntax::F.last_frame_idx, 3)? as usize;
                let gold = r.u32_bits(Syntax::F.gold_frame_idx, 3)? as usize;
                h.ref_frame_idx = set_frame_refs(seq, &ref_order_hint, h.order_hint, last, gold);
            }
        }
        for i in 0..REFS_PER_FRAME {
            r.scope_indexed(Syntax::F.reference_frame, i as u32, |r| {
                if !short_signaling {
                    h.ref_frame_idx[i] = r.u32_bits(Syntax::F.ref_frame_idx, 3)? as usize;
                }
                if let Some(ids) = seq.tools.frame_id_lengths {
                    let id_len = ids.delta + ids.additional;
                    let delta =
                        r.u32_bits(Syntax::F.delta_frame_id_minus_1, u32::from(ids.delta))? + 1;
                    let expected = h.current_frame_id.wrapping_sub(delta) & ((1 << id_len) - 1);
                    if refs[h.ref_frame_idx[i]].frame_id != expected {
                        return Err(r.field_error(
                            Syntax::F.delta_frame_id_minus_1,
                            Av1Error::Corrupt("reference frame ID differs from its slot"),
                        ));
                    }
                }
                Ok::<(), Av1Error>(())
            })?;
        }
        for &idx in &h.ref_frame_idx {
            if !ref_valid[idx] {
                return Err(Av1Error::Corrupt(
                    "a frame refers to a frame that was never decoded",
                ));
            }
        }
        if h.frame_size_override_flag && !h.error_resilient_mode {
            // frame_size_with_refs
            let mut found = false;
            for i in 0..REFS_PER_FRAME {
                if r.scope_indexed(Syntax::F.size_reference, i as u32, |r| {
                    r.bit(Syntax::F.found_ref)
                })? {
                    let slot = &refs[h.ref_frame_idx[i]];
                    h.upscaled_width = slot.upscaled_width;
                    h.frame_width = h.upscaled_width;
                    h.frame_height = slot.frame_height;
                    h.render_width = slot.render_width;
                    h.render_height = slot.render_height;
                    found = true;
                    break;
                }
            }
            if found {
                r.scope(Syntax::F.superres_params, |r| {
                    superres_params(r, seq, &mut h)
                })?;
                compute_image_size(&mut h);
            } else {
                r.scope(Syntax::F.frame_size, |r| frame_size(r, seq, &mut h))?;
                r.scope(Syntax::F.render_size, |r| render_size(r, &mut h))?;
            }
        } else {
            r.scope(Syntax::F.frame_size, |r| frame_size(r, seq, &mut h))?;
            r.scope(Syntax::F.render_size, |r| render_size(r, &mut h))?;
        }
        h.allow_high_precision_mv = if h.force_integer_mv {
            false
        } else {
            r.bit(Syntax::F.allow_high_precision_mv)?
        };
        h.interpolation_filter = if r.bit(Syntax::F.is_filter_switchable)? {
            SWITCHABLE
        } else {
            r.u32_bits(Syntax::F.interpolation_filter, 2)? as u8
        };
        h.is_motion_mode_switchable = r.bit(Syntax::F.is_motion_mode_switchable)?;
        h.use_ref_frame_mvs = if h.error_resilient_mode || !seq.tools.enable_ref_frame_mvs {
            false
        } else {
            r.bit(Syntax::F.use_ref_frame_mvs)?
        };
        for i in 0..REFS_PER_FRAME {
            let hint = ref_order_hint[h.ref_frame_idx[i]];
            h.order_hints[i + 1] = hint;
            h.ref_frame_sign_bias[i + 1] = seq.tools.order_hint_bits != 0
                && FrameHeader::relative_dist(seq, hint, h.order_hint) > 0;
        }
        // References must be a size the scaling process can use
        for &idx in &h.ref_frame_idx {
            let (rw, rh) = (refs[idx].upscaled_width, refs[idx].frame_height);
            if 2 * h.frame_width < rw
                || 2 * h.frame_height < rh
                || h.frame_width > 16 * rw
                || h.frame_height > 16 * rh
            {
                return Err(Av1Error::Corrupt(
                    "a reference frame's size is too different from the frame's",
                ));
            }
            if refs[idx].bit_depth != seq.color_config.bit_depth.as_u8()
                || refs[idx].subsampling
                    != (
                        seq.color_config.subsampling_x,
                        seq.color_config.subsampling_y,
                    )
            {
                return Err(Av1Error::Corrupt(
                    "a reference frame's format differs from the frame's",
                ));
            }
        }
    }
    h.disable_frame_end_update_cdf = if seq.reduced_still_picture_header || h.disable_cdf_update {
        true
    } else {
        r.bit(Syntax::F.disable_frame_end_update_cdf)?
    };
    h.past_independence = h.primary_ref_frame == PRIMARY_REF_NONE;
    if h.past_independence {
        // setup_past_independence
        h.seg = SegmentFeatures::default();
        h.prev_gm_params = default_gm_params();
        h.loop_filter_delta_enabled = true;
        h.loop_filter_ref_deltas = DEFAULT_LF_REF_DELTAS;
        h.loop_filter_mode_deltas = [0, 0];
    } else {
        // load_previous
        let prev = &refs[h.ref_frame_idx[usize::from(h.primary_ref_frame)]];
        h.prev_gm_params = prev.gm_params;
        h.loop_filter_ref_deltas = prev.loop_filter_ref_deltas;
        h.loop_filter_mode_deltas = prev.loop_filter_mode_deltas;
        h.seg = prev.seg;
    }
    r.scope(Syntax::F.tile_info, |r| tile_info(r, seq, &mut h))?;
    r.scope(Syntax::F.quantization_params, |r| {
        quantization_params(r, seq, &mut h)
    })?;
    r.scope(Syntax::F.segmentation_params, |r| {
        segmentation_params(r, &mut h)
    })?;
    // delta_q_params, delta_lf_params
    if h.base_q_idx > 0 {
        h.delta_q_present = r.bit(Syntax::F.delta_q_present)?;
    }
    if h.delta_q_present {
        h.delta_q_res = r.u32_bits(Syntax::F.delta_q_res, 2)?;
        if !h.allow_intrabc {
            h.delta_lf_present = r.bit(Syntax::F.delta_lf_present)?;
        }
        if h.delta_lf_present {
            h.delta_lf_res = r.u32_bits(Syntax::F.delta_lf_res, 2)?;
            h.delta_lf_multi = r.bit(Syntax::F.delta_lf_multi)?;
        }
    }
    h.coded_lossless = true;
    for seg in 0..MAX_SEGMENTS {
        let q = h.qindex(true, seg, 0);
        let lossless = q == 0
            && h.delta_q_y_dc == 0
            && h.delta_q_u_ac == 0
            && h.delta_q_u_dc == 0
            && h.delta_q_v_ac == 0
            && h.delta_q_v_dc == 0;
        h.lossless_array[seg] = lossless;
        if !lossless {
            h.coded_lossless = false;
        }
        if h.using_qmatrix {
            if lossless {
                h.seg_qm_level[0][seg] = 15;
                h.seg_qm_level[1][seg] = 15;
                h.seg_qm_level[2][seg] = 15;
            } else {
                h.seg_qm_level[0][seg] = h.qm_y;
                h.seg_qm_level[1][seg] = h.qm_u;
                h.seg_qm_level[2][seg] = h.qm_v;
            }
        }
    }
    h.all_lossless = h.coded_lossless && h.frame_width == h.upscaled_width;
    r.scope(Syntax::F.loop_filter_params, |r| {
        loop_filter_params(r, seq, &mut h)
    })?;
    r.scope(Syntax::F.cdef_params, |r| cdef_params(r, seq, &mut h))?;
    r.scope(Syntax::F.lr_params, |r| lr_params(r, seq, &mut h))?;
    h.tx_mode = if h.coded_lossless {
        ONLY_4X4
    } else if r.bit(Syntax::F.tx_mode_select)? {
        TX_MODE_SELECT
    } else {
        TX_MODE_LARGEST
    };
    h.reference_select = if h.frame_is_intra {
        false
    } else {
        r.bit(Syntax::F.reference_select)?
    };
    r.scope(Syntax::F.skip_mode_params, |r| {
        skip_mode_params(r, seq, &mut h, &ref_order_hint)
    })?;
    h.allow_warped_motion =
        if h.frame_is_intra || h.error_resilient_mode || !seq.tools.enable_warped_motion {
            false
        } else {
            r.bit(Syntax::F.allow_warped_motion)?
        };
    h.reduced_tx_set = r.bit(Syntax::F.reduced_tx_set)?;
    r.scope(Syntax::F.global_motion_params, |r| {
        global_motion_params(r, &mut h)
    })?;
    r.scope(Syntax::F.film_grain_params, |r| {
        film_grain_params(r, seq, &mut h, refs)
    })?;
    Ok(h)
}

fn frame_size(
    r: &mut impl BitCursor,
    seq: &SequenceHeader,
    h: &mut FrameHeader,
) -> Result<(), Av1Error> {
    if h.frame_size_override_flag {
        h.frame_width = r.u32_bits(
            Syntax::F.frame_width_minus_1,
            u32::from(seq.frame_size_bits().0),
        )? + 1;
        h.frame_height = r.u32_bits(
            Syntax::F.frame_height_minus_1,
            u32::from(seq.frame_size_bits().1),
        )? + 1;
        if h.frame_width > seq.max_frame_width.get() || h.frame_height > seq.max_frame_height.get()
        {
            return Err(Av1Error::Corrupt(
                "a frame is larger than its sequence allows",
            ));
        }
    } else {
        h.frame_width = seq.max_frame_width.get();
        h.frame_height = seq.max_frame_height.get();
    }
    r.scope(Syntax::F.superres_params, |r| superres_params(r, seq, h))?;
    compute_image_size(h);
    Ok(())
}

fn superres_params(
    r: &mut impl BitCursor,
    seq: &SequenceHeader,
    h: &mut FrameHeader,
) -> Result<(), Av1Error> {
    h.use_superres = seq.tools.enable_superres && r.bit(Syntax::F.use_superres)?;
    h.superres_denom = if h.use_superres {
        r.u32_bits(Syntax::F.coded_denom, 3)? + SUPERRES_DENOM_MIN
    } else {
        SUPERRES_NUM
    };
    h.upscaled_width = h.frame_width;
    h.frame_width = (h.upscaled_width * SUPERRES_NUM + h.superres_denom / 2) / h.superres_denom;
    Ok(())
}

fn compute_image_size(h: &mut FrameHeader) {
    h.mi_cols = 2 * ((h.frame_width as usize + 7) >> 3);
    h.mi_rows = 2 * ((h.frame_height as usize + 7) >> 3);
}

fn render_size(r: &mut impl BitCursor, h: &mut FrameHeader) -> Result<(), Av1Error> {
    if r.bit(Syntax::F.render_and_frame_size_different)? {
        h.render_width = r.u32_bits(Syntax::F.render_width_minus_1, 16)? + 1;
        h.render_height = r.u32_bits(Syntax::F.render_height_minus_1, 16)? + 1;
    } else {
        h.render_width = h.upscaled_width;
        h.render_height = h.frame_height;
    }
    Ok(())
}

/// The set frame refs process (section 7.8): the references from LAST and GOLDEN and the order hints.
fn set_frame_refs(
    seq: &SequenceHeader,
    ref_order_hint: &[u32; 8],
    order_hint: u32,
    last: usize,
    gold: usize,
) -> [usize; 7] {
    let mut idx = [-1i32; REFS_PER_FRAME];
    idx[0] = last as i32;
    idx[(GOLDEN_FRAME - LAST_FRAME) as usize] = gold as i32;
    let mut used = [false; 8];
    used[last] = true;
    used[gold] = true;
    let cur = 1i32 << (seq.tools.order_hint_bits - 1);
    let shifted: [i32; 8] = std::array::from_fn(|i| {
        cur + FrameHeader::relative_dist(seq, ref_order_hint[i], order_hint)
    });
    // find_latest_backward
    {
        let mut r = -1i32;
        let mut latest = 0;
        for i in 0..8 {
            let hint = shifted[i];
            if !used[i] && hint >= cur && (r < 0 || hint >= latest) {
                r = i as i32;
                latest = hint;
            }
        }
        if r >= 0 {
            idx[(ALTREF_FRAME - LAST_FRAME) as usize] = r;
            used[r as usize] = true;
        }
    }
    for target in [BWDREF_FRAME, ALTREF2_FRAME] {
        // find_earliest_backward
        let mut r = -1i32;
        let mut earliest = 0;
        for i in 0..8 {
            let hint = shifted[i];
            if !used[i] && hint >= cur && (r < 0 || hint < earliest) {
                r = i as i32;
                earliest = hint;
            }
        }
        if r >= 0 {
            idx[(target - LAST_FRAME) as usize] = r;
            used[r as usize] = true;
        }
    }
    for &ref_frame in REF_FRAME_LIST.iter() {
        let slot = (ref_frame as i8 - LAST_FRAME) as usize;
        if idx[slot] < 0 {
            // find_latest_forward
            let mut r = -1i32;
            let mut latest = 0;
            for i in 0..8 {
                let hint = shifted[i];
                if !used[i] && hint < cur && (r < 0 || hint >= latest) {
                    r = i as i32;
                    latest = hint;
                }
            }
            if r >= 0 {
                idx[slot] = r;
                used[r as usize] = true;
            }
        }
    }
    let mut r = -1i32;
    let mut earliest = 0;
    for i in 0..8 {
        let hint = shifted[i];
        if r < 0 || hint < earliest {
            r = i as i32;
            earliest = hint;
        }
    }
    std::array::from_fn(|i| {
        if idx[i] < 0 {
            r as usize
        } else {
            idx[i] as usize
        }
    })
}

fn tile_log2(blk_size: usize, target: usize) -> u32 {
    let mut k = 0;
    while (blk_size << k) < target {
        k += 1;
    }
    k
}

fn tile_info(
    r: &mut impl BitCursor,
    seq: &SequenceHeader,
    h: &mut FrameHeader,
) -> Result<(), Av1Error> {
    let sb128 = seq.tools.use_128x128_superblock;
    let sb_cols = if sb128 {
        (h.mi_cols + 31) >> 5
    } else {
        (h.mi_cols + 15) >> 4
    };
    let sb_rows = if sb128 {
        (h.mi_rows + 31) >> 5
    } else {
        (h.mi_rows + 15) >> 4
    };
    let sb_shift = if sb128 { 5 } else { 4 };
    let sb_size = sb_shift + 2;
    let max_tile_width_sb = MAX_TILE_WIDTH >> sb_size;
    let mut max_tile_area_sb = MAX_TILE_AREA >> (2 * sb_size);
    let min_log2_tile_cols = tile_log2(max_tile_width_sb, sb_cols);
    let max_log2_tile_cols = tile_log2(1, sb_cols.min(MAX_TILE_COLS));
    let max_log2_tile_rows = tile_log2(1, sb_rows.min(MAX_TILE_ROWS));
    let min_log2_tiles = min_log2_tile_cols.max(tile_log2(max_tile_area_sb, sb_rows * sb_cols));
    let t = &mut h.tile;
    t.mi_col_starts.clear();
    t.mi_row_starts.clear();
    if r.bit(Syntax::F.uniform_tile_spacing_flag)? {
        // Uniform spacing
        t.cols_log2 = min_log2_tile_cols;
        while t.cols_log2 < max_log2_tile_cols {
            if r.scope_indexed(
                Syntax::F.col_increment,
                t.cols_log2 - min_log2_tile_cols,
                |r| r.bit(Syntax::F.increment_tile_cols_log2),
            )? {
                t.cols_log2 += 1;
            } else {
                break;
            }
        }
        let tile_width_sb = (sb_cols + (1 << t.cols_log2) - 1) >> t.cols_log2;
        let mut start = 0;
        while start < sb_cols {
            t.mi_col_starts.push(start << sb_shift);
            start += tile_width_sb;
        }
        t.mi_col_starts.push(h.mi_cols);
        t.cols = t.mi_col_starts.len() - 1;
        let min_log2_tile_rows = min_log2_tiles.saturating_sub(t.cols_log2);
        t.rows_log2 = min_log2_tile_rows;
        while t.rows_log2 < max_log2_tile_rows {
            if r.scope_indexed(
                Syntax::F.row_increment,
                t.rows_log2 - min_log2_tile_rows,
                |r| r.bit(Syntax::F.increment_tile_rows_log2),
            )? {
                t.rows_log2 += 1;
            } else {
                break;
            }
        }
        let tile_height_sb = (sb_rows + (1 << t.rows_log2) - 1) >> t.rows_log2;
        let mut start = 0;
        while start < sb_rows {
            t.mi_row_starts.push(start << sb_shift);
            start += tile_height_sb;
        }
        t.mi_row_starts.push(h.mi_rows);
        t.rows = t.mi_row_starts.len() - 1;
    } else {
        let mut widest_tile_sb = 0;
        let mut start = 0;
        while start < sb_cols {
            if t.mi_col_starts.len() >= MAX_TILE_COLS {
                return Err(Av1Error::Corrupt("a frame has too many tile columns"));
            }
            t.mi_col_starts.push(start << sb_shift);
            let max_width = (sb_cols - start).min(max_tile_width_sb);
            let size = r.scope_indexed(
                Syntax::F.tile_width,
                t.mi_col_starts.len() as u32 - 1,
                |r| r.ns(Syntax::F.width_in_sbs_minus_1, max_width as u32),
            )? as usize
                + 1;
            widest_tile_sb = widest_tile_sb.max(size);
            start += size;
        }
        t.mi_col_starts.push(h.mi_cols);
        t.cols = t.mi_col_starts.len() - 1;
        t.cols_log2 = tile_log2(1, t.cols);
        if min_log2_tiles > 0 {
            max_tile_area_sb = (sb_rows * sb_cols) >> (min_log2_tiles + 1);
        } else {
            max_tile_area_sb = sb_rows * sb_cols;
        }
        let max_tile_height_sb = (max_tile_area_sb / widest_tile_sb.max(1)).max(1);
        let mut start = 0;
        while start < sb_rows {
            if t.mi_row_starts.len() >= MAX_TILE_ROWS {
                return Err(Av1Error::Corrupt("a frame has too many tile rows"));
            }
            t.mi_row_starts.push(start << sb_shift);
            let max_height = (sb_rows - start).min(max_tile_height_sb);
            start += r.scope_indexed(
                Syntax::F.tile_height,
                t.mi_row_starts.len() as u32 - 1,
                |r| r.ns(Syntax::F.height_in_sbs_minus_1, max_height as u32),
            )? as usize
                + 1;
        }
        t.mi_row_starts.push(h.mi_rows);
        t.rows = t.mi_row_starts.len() - 1;
        t.rows_log2 = tile_log2(1, t.rows);
    }
    // The last tile may start past the frame's edge when sizes are coded; keep the starts in order
    for v in [&mut t.mi_col_starts, &mut t.mi_row_starts] {
        let end = *v.last().unwrap_or(&0);
        for s in v.iter_mut() {
            *s = (*s).min(end);
        }
    }
    if t.cols_log2 > 0 || t.rows_log2 > 0 {
        t.context_update_tile_id =
            r.u32_bits(Syntax::F.context_update_tile_id, t.rows_log2 + t.cols_log2)? as usize;
        t.tile_size_bytes = r.u32_bits(Syntax::F.tile_size_bytes_minus_1, 2)? + 1;
        if t.context_update_tile_id >= t.cols * t.rows {
            return Err(Av1Error::Corrupt(
                "the tile chosen for the context update isn't in the frame",
            ));
        }
    } else {
        t.context_update_tile_id = 0;
    }
    Ok(())
}

fn read_delta_q(r: &mut impl BitCursor) -> Result<i32, Av1Error> {
    Ok(if r.bit(Syntax::F.delta_coded)? {
        r.su(Syntax::F.delta_q, 7)?
    } else {
        0
    })
}

fn quantization_params(
    r: &mut impl BitCursor,
    seq: &SequenceHeader,
    h: &mut FrameHeader,
) -> Result<(), Av1Error> {
    h.base_q_idx = r.u32_bits(Syntax::F.base_q_idx, 8)? as i32;
    h.delta_q_y_dc = r.scope(Syntax::F.delta_q_y_dc, read_delta_q)?;
    if seq.color_config.num_planes() > 1 {
        let diff_uv_delta =
            seq.color_config.separate_uv_delta_q && r.bit(Syntax::F.diff_uv_delta)?;
        h.delta_q_u_dc = r.scope(Syntax::F.delta_q_u_dc, read_delta_q)?;
        h.delta_q_u_ac = r.scope(Syntax::F.delta_q_u_ac, read_delta_q)?;
        if diff_uv_delta {
            h.delta_q_v_dc = r.scope(Syntax::F.delta_q_v_dc, read_delta_q)?;
            h.delta_q_v_ac = r.scope(Syntax::F.delta_q_v_ac, read_delta_q)?;
        } else {
            h.delta_q_v_dc = h.delta_q_u_dc;
            h.delta_q_v_ac = h.delta_q_u_ac;
        }
    }
    h.using_qmatrix = r.bit(Syntax::F.using_qmatrix)?;
    if h.using_qmatrix {
        h.qm_y = r.u32_bits(Syntax::F.qm_y, 4)? as u8;
        h.qm_u = r.u32_bits(Syntax::F.qm_u, 4)? as u8;
        h.qm_v = if !seq.color_config.separate_uv_delta_q {
            h.qm_u
        } else {
            r.u32_bits(Syntax::F.qm_v, 4)? as u8
        };
    }
    Ok(())
}

fn segmentation_params(r: &mut impl BitCursor, h: &mut FrameHeader) -> Result<(), Av1Error> {
    h.segmentation_enabled = r.bit(Syntax::F.segmentation_enabled)?;
    if h.segmentation_enabled {
        let update_data = if h.primary_ref_frame == PRIMARY_REF_NONE {
            h.segmentation_update_map = true;
            h.segmentation_temporal_update = false;
            true
        } else {
            h.segmentation_update_map = r.bit(Syntax::F.segmentation_update_map)?;
            if h.segmentation_update_map {
                h.segmentation_temporal_update = r.bit(Syntax::F.segmentation_temporal_update)?;
            }
            r.bit(Syntax::F.segmentation_update_data)?
        };
        if update_data {
            for i in 0..MAX_SEGMENTS {
                r.scope_indexed(Syntax::F.segment, i as u32, |r| {
                    for j in 0..SEG_LVL_MAX {
                        r.scope_indexed(Syntax::F.seg_feature, j as u32, |r| {
                            let enabled = r.bit(Syntax::F.feature_enabled)?;
                            h.seg.enabled[i][j] = enabled;
                            let mut clipped = 0;
                            if enabled {
                                let bits = u32::from(SEGMENTATION_FEATURE_BITS[j]);
                                let limit = SEGMENTATION_FEATURE_MAX[j];
                                if SEGMENTATION_FEATURE_SIGNED[j] == 1 {
                                    clipped = r
                                        .su(Syntax::F.feature_value, 1 + bits)?
                                        .clamp(-limit, limit);
                                } else {
                                    clipped = (r.u32_bits(Syntax::F.feature_value, bits)? as i32)
                                        .clamp(0, limit);
                                }
                            }
                            h.seg.data[i][j] = clipped;
                            Ok::<(), Av1Error>(())
                        })?;
                    }
                    Ok::<(), Av1Error>(())
                })?;
            }
        }
    } else {
        h.seg = SegmentFeatures::default();
    }
    h.seg_id_pre_skip = false;
    h.last_active_seg_id = 0;
    for i in 0..MAX_SEGMENTS {
        for j in 0..SEG_LVL_MAX {
            if h.seg.enabled[i][j] {
                h.last_active_seg_id = i as u8;
                if j >= SEG_LVL_REF_FRAME {
                    h.seg_id_pre_skip = true;
                }
            }
        }
    }
    Ok(())
}

fn loop_filter_params(
    r: &mut impl BitCursor,
    seq: &SequenceHeader,
    h: &mut FrameHeader,
) -> Result<(), Av1Error> {
    if h.coded_lossless || h.allow_intrabc {
        h.loop_filter_level = [0; 4];
        h.loop_filter_ref_deltas = DEFAULT_LF_REF_DELTAS;
        h.loop_filter_mode_deltas = [0, 0];
        return Ok(());
    }
    h.loop_filter_level[0] = r.u32_bits(Syntax::F.loop_filter_level_y_v, 6)? as i32;
    h.loop_filter_level[1] = r.u32_bits(Syntax::F.loop_filter_level_y_h, 6)? as i32;
    if seq.color_config.num_planes() > 1
        && (h.loop_filter_level[0] != 0 || h.loop_filter_level[1] != 0)
    {
        h.loop_filter_level[2] = r.u32_bits(Syntax::F.loop_filter_level_u, 6)? as i32;
        h.loop_filter_level[3] = r.u32_bits(Syntax::F.loop_filter_level_v, 6)? as i32;
    }
    h.loop_filter_sharpness = r.u32_bits(Syntax::F.loop_filter_sharpness, 3)? as i32;
    h.loop_filter_delta_enabled = r.bit(Syntax::F.loop_filter_delta_enabled)?;
    if h.loop_filter_delta_enabled && r.bit(Syntax::F.loop_filter_delta_update)? {
        for i in 0..8 {
            r.scope_indexed(Syntax::F.ref_delta, i as u32, |r| {
                if r.bit(Syntax::F.update_ref_delta)? {
                    h.loop_filter_ref_deltas[i] = r.su(Syntax::F.loop_filter_ref_delta, 7)?;
                }
                Ok::<(), Av1Error>(())
            })?;
        }
        for i in 0..2 {
            r.scope_indexed(Syntax::F.mode_delta, i as u32, |r| {
                if r.bit(Syntax::F.update_mode_delta)? {
                    h.loop_filter_mode_deltas[i] = r.su(Syntax::F.loop_filter_mode_delta, 7)?;
                }
                Ok::<(), Av1Error>(())
            })?;
        }
    }
    Ok(())
}

fn cdef_params(
    r: &mut impl BitCursor,
    seq: &SequenceHeader,
    h: &mut FrameHeader,
) -> Result<(), Av1Error> {
    if h.coded_lossless || h.allow_intrabc || !seq.tools.enable_cdef {
        h.cdef_bits = 0;
        h.cdef_y_pri_strength[0] = 0;
        h.cdef_y_sec_strength[0] = 0;
        h.cdef_uv_pri_strength[0] = 0;
        h.cdef_uv_sec_strength[0] = 0;
        h.cdef_damping = 3;
        return Ok(());
    }
    h.cdef_damping = r.u32_bits(Syntax::F.cdef_damping_minus_3, 2)? as i32 + 3;
    h.cdef_bits = r.u32_bits(Syntax::F.cdef_bits, 2)?;
    for i in 0..(1 << h.cdef_bits) {
        r.scope_indexed(Syntax::F.cdef_strength, i as u32, |r| {
            h.cdef_y_pri_strength[i] = r.u32_bits(Syntax::F.cdef_y_pri_strength, 4)? as i32;
            h.cdef_y_sec_strength[i] = r.u32_bits(Syntax::F.cdef_y_sec_strength, 2)? as i32;
            if h.cdef_y_sec_strength[i] == 3 {
                h.cdef_y_sec_strength[i] += 1;
            }
            if seq.color_config.num_planes() > 1 {
                h.cdef_uv_pri_strength[i] = r.u32_bits(Syntax::F.cdef_uv_pri_strength, 4)? as i32;
                h.cdef_uv_sec_strength[i] = r.u32_bits(Syntax::F.cdef_uv_sec_strength, 2)? as i32;
                if h.cdef_uv_sec_strength[i] == 3 {
                    h.cdef_uv_sec_strength[i] += 1;
                }
            }
            Ok::<(), Av1Error>(())
        })?;
    }
    Ok(())
}

fn lr_params(
    r: &mut impl BitCursor,
    seq: &SequenceHeader,
    h: &mut FrameHeader,
) -> Result<(), Av1Error> {
    h.frame_restoration_type = [RESTORE_NONE; 3];
    h.uses_lr = false;
    if h.all_lossless || h.allow_intrabc || !seq.tools.enable_restoration {
        return Ok(());
    }
    let mut uses_chroma_lr = false;
    for i in 0..seq.color_config.num_planes() {
        let t = REMAP_LR_TYPE[r.scope_indexed(Syntax::F.restoration_plane, i as u32, |r| {
            r.u32_bits(Syntax::F.lr_type, 2)
        })? as usize];
        h.frame_restoration_type[i] = t;
        if t != RESTORE_NONE {
            h.uses_lr = true;
            if i > 0 {
                uses_chroma_lr = true;
            }
        }
    }
    if h.uses_lr {
        let mut shift;
        if seq.tools.use_128x128_superblock {
            shift = r.u32_bits(Syntax::F.lr_unit_shift, 1)? + 1;
        } else {
            shift = r.u32_bits(Syntax::F.lr_unit_shift, 1)?;
            if shift == 1 {
                shift += r.u32_bits(Syntax::F.lr_unit_extra_shift, 1)?;
            }
        }
        h.loop_restoration_size[0] = 256 >> (2 - shift);
        let uv_shift =
            if seq.color_config.subsampling_x && seq.color_config.subsampling_y && uses_chroma_lr {
                r.u32_bits(Syntax::F.lr_uv_shift, 1)?
            } else {
                0
            };
        h.loop_restoration_size[1] = h.loop_restoration_size[0] >> uv_shift;
        h.loop_restoration_size[2] = h.loop_restoration_size[0] >> uv_shift;
    }
    Ok(())
}

fn skip_mode_params(
    r: &mut impl BitCursor,
    seq: &SequenceHeader,
    h: &mut FrameHeader,
    ref_order_hint: &[u32; 8],
) -> Result<(), Av1Error> {
    let mut allowed = false;
    if !(h.frame_is_intra || !h.reference_select || seq.tools.order_hint_bits == 0) {
        let dist = |a: u32, b: u32| FrameHeader::relative_dist(seq, a, b);
        let mut forward_idx = -1i32;
        let mut backward_idx = -1i32;
        let mut forward_hint = 0;
        let mut backward_hint = 0;
        for i in 0..REFS_PER_FRAME {
            let ref_hint = ref_order_hint[h.ref_frame_idx[i]];
            if dist(ref_hint, h.order_hint) < 0 {
                if forward_idx < 0 || dist(ref_hint, forward_hint) > 0 {
                    forward_idx = i as i32;
                    forward_hint = ref_hint;
                }
            } else if dist(ref_hint, h.order_hint) > 0
                && (backward_idx < 0 || dist(ref_hint, backward_hint) < 0)
            {
                backward_idx = i as i32;
                backward_hint = ref_hint;
            }
        }
        if forward_idx < 0 {
            allowed = false;
        } else if backward_idx >= 0 {
            allowed = true;
            h.skip_mode_frame = [
                LAST_FRAME + forward_idx.min(backward_idx) as i8,
                LAST_FRAME + forward_idx.max(backward_idx) as i8,
            ];
        } else {
            let mut second_idx = -1i32;
            let mut second_hint = 0;
            for i in 0..REFS_PER_FRAME {
                let ref_hint = ref_order_hint[h.ref_frame_idx[i]];
                if dist(ref_hint, forward_hint) < 0
                    && (second_idx < 0 || dist(ref_hint, second_hint) > 0)
                {
                    second_idx = i as i32;
                    second_hint = ref_hint;
                }
            }
            if second_idx >= 0 {
                allowed = true;
                h.skip_mode_frame = [
                    LAST_FRAME + forward_idx.min(second_idx) as i8,
                    LAST_FRAME + forward_idx.max(second_idx) as i8,
                ];
            }
        }
    }
    h.skip_mode_present = allowed && r.bit(Syntax::F.skip_mode_present)?;
    Ok(())
}

fn global_motion_params(r: &mut impl BitCursor, h: &mut FrameHeader) -> Result<(), Av1Error> {
    h.gm_type = [IDENTITY; 8];
    h.gm_params = default_gm_params();
    if h.frame_is_intra {
        return Ok(());
    }
    for rf in 1..8 {
        r.scope_indexed(Syntax::F.global_motion, rf as u32, |r| {
            let typ = if r.bit(Syntax::F.is_global)? {
                if r.bit(Syntax::F.is_rot_zoom)? {
                    ROTZOOM
                } else if r.bit(Syntax::F.is_translation)? {
                    TRANSLATION
                } else {
                    AFFINE
                }
            } else {
                IDENTITY
            };
            h.gm_type[rf] = typ;
            if typ >= ROTZOOM {
                r.scope_indexed(Syntax::F.global_param, 2, |r| {
                    read_global_param(r, h, typ, rf, 2)
                })?;
                r.scope_indexed(Syntax::F.global_param, 3, |r| {
                    read_global_param(r, h, typ, rf, 3)
                })?;
                if typ == AFFINE {
                    r.scope_indexed(Syntax::F.global_param, 4, |r| {
                        read_global_param(r, h, typ, rf, 4)
                    })?;
                    r.scope_indexed(Syntax::F.global_param, 5, |r| {
                        read_global_param(r, h, typ, rf, 5)
                    })?;
                } else {
                    h.gm_params[rf][4] = -h.gm_params[rf][3];
                    h.gm_params[rf][5] = h.gm_params[rf][2];
                }
            }
            if typ >= TRANSLATION {
                r.scope_indexed(Syntax::F.global_param, 0, |r| {
                    read_global_param(r, h, typ, rf, 0)
                })?;
                r.scope_indexed(Syntax::F.global_param, 1, |r| {
                    read_global_param(r, h, typ, rf, 1)
                })?;
            }
            Ok::<(), Av1Error>(())
        })?;
    }
    Ok(())
}

fn read_global_param(
    r: &mut impl BitCursor,
    h: &mut FrameHeader,
    typ: u8,
    rf: usize,
    idx: usize,
) -> Result<(), Av1Error> {
    let hp = u32::from(!h.allow_high_precision_mv);
    let (abs_bits, prec_bits) = if idx < 2 {
        if typ == TRANSLATION {
            (9 - hp, 3 - hp)
        } else {
            (12, 6)
        }
    } else {
        (12, 15)
    };
    let prec_diff = WARPEDMODEL_PREC_BITS as u32 - prec_bits;
    let round = if idx % 3 == 2 {
        1 << WARPEDMODEL_PREC_BITS
    } else {
        0
    };
    let sub = if idx % 3 == 2 { 1 << prec_bits } else { 0 };
    let mx = 1i32 << abs_bits;
    let rr = (h.prev_gm_params[rf][idx] >> prec_diff) - sub;
    h.gm_params[rf][idx] =
        (decode_signed_subexp_with_ref(r, -mx, mx + 1, rr)? << prec_diff) + round;
    Ok(())
}

fn decode_signed_subexp_with_ref(
    r: &mut impl BitCursor,
    low: i32,
    high: i32,
    rr: i32,
) -> Result<i32, Av1Error> {
    let x = decode_unsigned_subexp_with_ref(r, high - low, rr - low)?;
    Ok(x + low)
}

fn decode_unsigned_subexp_with_ref(
    r: &mut impl BitCursor,
    mx: i32,
    rr: i32,
) -> Result<i32, Av1Error> {
    let v = decode_subexp(r, mx)?;
    Ok(if (rr << 1) <= mx {
        inverse_recenter(rr, v)
    } else {
        mx - 1 - inverse_recenter(mx - 1 - rr, v)
    })
}

fn decode_subexp(r: &mut impl BitCursor, num_syms: i32) -> Result<i32, Av1Error> {
    let mut i = 0;
    let mut mk = 0;
    let k = 3;
    loop {
        let b2 = if i > 0 { k + i - 1 } else { k };
        let a = 1 << b2;
        if num_syms <= mk + 3 * a {
            return Ok(r.ns(Syntax::F.subexp_final, (num_syms - mk) as u32)? as i32 + mk);
        } else if r.scope_indexed(Syntax::F.subexp_step, i as u32, |r| {
            r.bit(Syntax::F.subexp_more)
        })? {
            i += 1;
            mk += a;
            if i > 24 {
                return Err(Av1Error::Corrupt("subexponential value is too large"));
            }
        } else {
            return Ok(r.u32_bits(Syntax::F.subexp_value, b2 as u32)? as i32 + mk);
        }
    }
}

pub fn inverse_recenter(r: i32, v: i32) -> i32 {
    if v > 2 * r {
        v
    } else if v & 1 == 1 {
        r - ((v + 1) >> 1)
    } else {
        r + (v >> 1)
    }
}

fn film_grain_params(
    r: &mut impl BitCursor,
    seq: &SequenceHeader,
    h: &mut FrameHeader,
    refs: &[RefSlot; 8],
) -> Result<(), Av1Error> {
    let g = &mut h.film_grain;
    *g = FilmGrainParams::default();
    if !seq.film_grain_params_present || (!h.show_frame && !h.showable_frame) {
        return Ok(());
    }
    g.apply_grain = r.bit(Grain::F.apply_grain)?;
    if !g.apply_grain {
        *g = FilmGrainParams::default();
        return Ok(());
    }
    g.grain_seed = r.u32_bits(Grain::F.grain_seed, 16)?;
    g.update_grain = if h.frame_type == INTER_FRAME {
        r.bit(Grain::F.update_grain)?
    } else {
        true
    };
    if !g.update_grain {
        let idx = r.u32_bits(Grain::F.film_grain_params_ref_idx, 3)? as usize;
        if !h.ref_frame_idx.contains(&idx) {
            return Err(Av1Error::Corrupt(
                "film grain is taken from a frame that isn't a reference",
            ));
        }
        let seed = g.grain_seed;
        *g = refs[idx].film_grain.clone();
        g.grain_seed = seed;
        return Ok(());
    }
    g.num_y_points = r.u32_bits(Grain::F.num_y_points, 4)? as usize;
    if g.num_y_points > 14 {
        return Err(Av1Error::Corrupt("film grain has too many luma points"));
    }
    for i in 0..g.num_y_points {
        r.scope_indexed(Grain::F.y_point, i as u32, |r| {
            g.point_y_value[i] = r.u32_bits(Grain::F.point_y_value, 8)? as u8;
            g.point_y_scaling[i] = r.u32_bits(Grain::F.point_y_scaling, 8)? as u8;
            Ok::<(), Av1Error>(())
        })?;
    }
    let mono = seq.color_config.mono_chrome;
    g.chroma_scaling_from_luma = if mono {
        false
    } else {
        r.bit(Grain::F.chroma_scaling_from_luma)?
    };
    if mono
        || g.chroma_scaling_from_luma
        || (seq.color_config.subsampling_x && seq.color_config.subsampling_y && g.num_y_points == 0)
    {
        g.num_cb_points = 0;
        g.num_cr_points = 0;
    } else {
        g.num_cb_points = r.u32_bits(Grain::F.num_cb_points, 4)? as usize;
        if g.num_cb_points > 10 {
            return Err(Av1Error::Corrupt("film grain has too many chroma points"));
        }
        for i in 0..g.num_cb_points {
            r.scope_indexed(Grain::F.cb_point, i as u32, |r| {
                g.point_cb_value[i] = r.u32_bits(Grain::F.point_cb_value, 8)? as u8;
                g.point_cb_scaling[i] = r.u32_bits(Grain::F.point_cb_scaling, 8)? as u8;
                Ok::<(), Av1Error>(())
            })?;
        }
        g.num_cr_points = r.u32_bits(Grain::F.num_cr_points, 4)? as usize;
        if g.num_cr_points > 10 {
            return Err(Av1Error::Corrupt("film grain has too many chroma points"));
        }
        for i in 0..g.num_cr_points {
            r.scope_indexed(Grain::F.cr_point, i as u32, |r| {
                g.point_cr_value[i] = r.u32_bits(Grain::F.point_cr_value, 8)? as u8;
                g.point_cr_scaling[i] = r.u32_bits(Grain::F.point_cr_scaling, 8)? as u8;
                Ok::<(), Av1Error>(())
            })?;
        }
    }
    // The points must increase, or the scaling lookup would divide by zero
    for (values, n) in [
        (&g.point_y_value, g.num_y_points),
        (&g.point_cb_value, g.num_cb_points),
        (&g.point_cr_value, g.num_cr_points),
    ] {
        if (1..n).any(|i| values[i] <= values[i - 1]) {
            return Err(Av1Error::Corrupt("film grain's points aren't in order"));
        }
    }
    g.grain_scaling_minus_8 = r.u32_bits(Grain::F.grain_scaling_minus_8, 2)? as u8;
    g.ar_coeff_lag = r.u32_bits(Grain::F.ar_coeff_lag, 2)? as usize;
    let num_pos_luma = 2 * g.ar_coeff_lag * (g.ar_coeff_lag + 1);
    let num_pos_chroma = if g.num_y_points > 0 {
        num_pos_luma + 1
    } else {
        num_pos_luma
    };
    if g.num_y_points > 0 {
        for i in 0..num_pos_luma {
            r.scope_indexed(Grain::F.y_coeff, i as u32, |r| {
                g.ar_coeffs_y_plus_128[i] = r.u32_bits(Grain::F.ar_coeffs_y_plus_128, 8)? as u8;
                Ok::<(), Av1Error>(())
            })?;
        }
    }
    if g.chroma_scaling_from_luma || g.num_cb_points > 0 {
        for i in 0..num_pos_chroma {
            r.scope_indexed(Grain::F.cb_coeff, i as u32, |r| {
                g.ar_coeffs_cb_plus_128[i] = r.u32_bits(Grain::F.ar_coeffs_cb_plus_128, 8)? as u8;
                Ok::<(), Av1Error>(())
            })?;
        }
    }
    if g.chroma_scaling_from_luma || g.num_cr_points > 0 {
        for i in 0..num_pos_chroma {
            r.scope_indexed(Grain::F.cr_coeff, i as u32, |r| {
                g.ar_coeffs_cr_plus_128[i] = r.u32_bits(Grain::F.ar_coeffs_cr_plus_128, 8)? as u8;
                Ok::<(), Av1Error>(())
            })?;
        }
    }
    g.ar_coeff_shift_minus_6 = r.u32_bits(Grain::F.ar_coeff_shift_minus_6, 2)? as u8;
    g.grain_scale_shift = r.u32_bits(Grain::F.grain_scale_shift, 2)? as u8;
    if g.num_cb_points > 0 {
        g.cb_mult = r.u32_bits(Grain::F.cb_mult, 8)? as u8;
        g.cb_luma_mult = r.u32_bits(Grain::F.cb_luma_mult, 8)? as u8;
        g.cb_offset = r.u32_bits(Grain::F.cb_offset, 9)? as u16;
    }
    if g.num_cr_points > 0 {
        g.cr_mult = r.u32_bits(Grain::F.cr_mult, 8)? as u8;
        g.cr_luma_mult = r.u32_bits(Grain::F.cr_luma_mult, 8)? as u8;
        g.cr_offset = r.u32_bits(Grain::F.cr_offset, 9)? as u16;
    }
    g.overlap_flag = r.bit(Grain::F.overlap_flag)?;
    g.clip_to_restricted_range = r.bit(Grain::F.clip_to_restricted_range)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::{ByteReader, MsbBitReader as BitReader};

    fn seq(order_hint_bits: u32) -> SequenceHeader {
        let mut s = super::super::sequence::test_sequence();
        s.tools.order_hint_bits = order_hint_bits as u8;
        s
    }

    #[test]
    fn display_id_uses_the_signalled_width_and_must_match_the_slot() {
        let mut s = seq(0);
        s.tools.frame_id_lengths = Some(crate::seq::Av1FrameIdLengths {
            delta: 2,
            additional: 1,
        });

        let mut refs = std::array::from_fn(|_| RefSlot::default());
        refs[2].valid = true;
        refs[2].showable = true;
        refs[2].frame_type = INTER_FRAME;
        refs[2].frame_id = 5;
        let obu = Av1ObuHeader::new(Av1ObuType::FrameHeader);

        // show_existing, slot 2, display_frame_id 5 and a trailing one.
        let mut reader = ByteReader::from_slice(&[0b1010_1011]);
        FrameHeader::parse(&mut reader, &s, &refs, obu).unwrap();
        assert!(!reader.has_remaining());
        refs[2].showable = false;
        assert!(matches!(
            FrameHeader::parse(&mut ByteReader::from_slice(&[0b1010_1011]), &s, &refs, obu),
            Err(Av1Error::Corrupt(_))
        ));
        refs[2].showable = true;
        assert!(matches!(
            FrameHeader::parse(&mut ByteReader::from_slice(&[0b1010_1001]), &s, &refs, obu),
            Err(Av1Error::Corrupt(_))
        ));
    }

    #[test]
    fn relative_distances_wrap() {
        let s = seq(7);
        assert_eq!(FrameHeader::relative_dist(&s, 5, 3), 2);
        assert_eq!(FrameHeader::relative_dist(&s, 3, 5), -2);
        assert_eq!(FrameHeader::relative_dist(&s, 1, 127), 2);
        assert_eq!(FrameHeader::relative_dist(&s, 127, 1), -2);
        assert_eq!(FrameHeader::relative_dist(&seq(0), 9, 1), 0);
    }

    #[test]
    fn frame_refs_from_short_signalling() {
        // Slots hold order hints 0..7 around a current frame at 4; LAST is slot 3, GOLDEN slot 0
        let s = seq(7);
        let hints = [0, 1, 2, 3, 5, 6, 7, 8];
        let idx = set_frame_refs(&s, &hints, 4, 3, 0);
        assert_eq!(idx[0], 3); // LAST
        assert_eq!(idx[3], 0); // GOLDEN
        assert_eq!(idx[6], 7); // ALTREF: the latest backward
        assert_eq!(idx[4], 4); // BWDREF: the earliest backward
        assert_eq!(idx[5], 5); // ALTREF2: the next
        assert_eq!(idx[1], 2); // LAST2: the latest forward left
        assert_eq!(idx[2], 1); // LAST3
    }

    #[test]
    fn recentering_and_subexponential_codes() {
        assert_eq!(inverse_recenter(5, 20), 20);
        assert_eq!(inverse_recenter(5, 3), 3);
        assert_eq!(inverse_recenter(5, 4), 7);
        // decode_subexp(numSyms 100): first bit 0 then 3 bits
        let mut r = BitReader::new(&[0b0101_0000]);
        assert_eq!(decode_subexp(&mut r, 100).unwrap(), 5);
        // A run of ones stops at the end of the data
        let mut r = BitReader::new(&[0xff; 2]);
        assert!(decode_subexp(&mut r, i32::MAX).is_err());
    }

    #[test]
    fn tiles_follow_the_frame_size() {
        let s = crate::decode::sequence::test_sequence();
        let mut h = FrameHeader {
            mi_cols: 2 * 80,
            mi_rows: 2 * 45,
            ..Default::default()
        };
        // Uniform spacing, then no increments: one tile
        let mut r = BitReader::new(&[0b1000_0000]);
        tile_info(&mut r, &s, &mut h).unwrap();
        assert_eq!((h.tile.cols, h.tile.rows), (1, 1));
        assert_eq!(h.tile.mi_col_starts, vec![0, 160]);
        // Uniform spacing, one more column, one more row: 2x2 tiles, 5 superblocks across and 3 down at most
        let mut r = BitReader::new(&[0b1101_0000, 0b1000_0000]);
        tile_info(&mut r, &s, &mut h).unwrap();
        assert_eq!((h.tile.cols, h.tile.rows), (2, 2));
        assert_eq!(h.tile.mi_col_starts, vec![0, 80, 160]);
        assert_eq!(h.tile.mi_row_starts, vec![0, 48, 90]);
        assert_eq!(
            (h.tile.context_update_tile_id, h.tile.tile_size_bytes),
            (0, 2)
        );
    }
}
