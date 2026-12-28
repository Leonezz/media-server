//! Motion, screen content, transforms and entropy settings at sequence scope.

use crate::errors::{Av2CodecError, Av2CodecResult};
use wire_codec::{BitCursor, InspectLabel, WireSchema};

pub(crate) const MOTION_MODES: usize = 5;
pub(crate) const INTERINTRA: usize = 1;
pub(crate) const DELTAWARP: usize = 3;
pub(crate) const MAX_REF_MV_STACK_SIZE: u32 = 6;
pub(crate) const MAX_REF_BV_STACK_SIZE: u32 = 4;

/// AV2 Table 6.5 optical flow signalling mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "av2.enable_opfl_refine", spec = media_standards::AV2, clause = "6.4.6")]
#[repr(u8)]
pub enum Av2OpticalFlow {
    #[inspect(label = "REFINE_NONE")]
    None = 0,
    #[inspect(label = "REFINE_SWITCHABLE")]
    Switchable = 1,
    #[inspect(label = "REFINE_ALL")]
    All = 2,
    #[inspect(label = "REFINE_AUTO")]
    Auto = 3,
}

impl TryFrom<u8> for Av2OpticalFlow {
    type Error = Av2CodecError;
    fn try_from(value: u8) -> Av2CodecResult<Self> {
        match value {
            0 => Ok(Self::None),
            1 => Ok(Self::Switchable),
            2 => Ok(Self::All),
            3 => Ok(Self::Auto),
            _ => Err(Av2CodecError::invalid("enable_opfl_refine", value)),
        }
    }
}

impl From<Av2OpticalFlow> for u8 {
    fn from(value: Av2OpticalFlow) -> Self {
        value as u8
    }
}

/// Motion prediction and reference management. Unavailable tools are disabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sequence_inter_config", spec = media_standards::AV2, syntax = "5.4.6", semantics = "6.4.6")]
#[wire_scope(
    motion_mode,
    doc = "An optional prediction mode indexed by the AV2 motion mode number."
)]
#[wire_transient(
    explicit_num_ref_frames,
    doc = "Signals an explicit reference slot count."
)]
pub struct Av2SequenceInterConfig {
    /// Sequence motion mode switches. Simple translation has no coded flag.
    pub seq_enabled_motion_modes: [bool; MOTION_MODES],
    /// Allow individual frames to override the sequence motion modes.
    pub seq_frame_motion_modes_present_flag: bool,
    /// Allow six-parameter warp deltas.
    pub enable_six_param_warp_delta: bool,
    /// Allow masked compound prediction.
    pub enable_masked_compound: bool,
    /// Allow reference-frame motion vectors.
    pub enable_ref_frame_mvs: bool,
    /// Limit processing to one motion field.
    pub reduced_ref_frame_mvs_mode: bool,
    /// Width of order hints minus one, absent for a single picture.
    pub order_hint_bits_minus_1: Option<u8>,
    /// Use a bank of previously observed motion vectors.
    pub enable_refmvbank: bool,
    /// Disable dynamic reference list reordering.
    pub disable_drl_reorder: bool,
    /// Apply the constrained reordering mode.
    pub constrain_drl_reorder: bool,
    /// Signal the reference mapping explicitly.
    pub explicit_ref_frame_map: bool,
    /// Explicit reference slot count minus one.
    pub num_ref_frames_minus_1: Option<u8>,
    /// Width of a long-term reference identifier.
    pub long_term_frame_id_bits: u8,
    /// Maximum DRL width for inter blocks minus one.
    pub seq_max_drl_bits_minus_1: u8,
    /// Allow frame overrides of the inter DRL width.
    pub allow_frame_max_drl_bits: bool,
    /// Maximum DRL width for block vector prediction minus one.
    pub seq_max_bvp_drl_bits_minus_1: u8,
    /// Allow frame overrides of the block-vector DRL width.
    pub allow_frame_max_bvp_drl_bits: bool,
    /// Reference count available to same-reference compound prediction.
    pub num_same_ref_compound: u8,
    /// Allow temporal interpolated prediction (TIP).
    pub enable_tip: bool,
    /// Disallow a TIP frame as output.
    pub disable_tip_output: bool,
    /// Fill holes in the TIP motion field.
    pub enable_tip_hole_fill: bool,
    /// Enable motion vector trajectory analysis.
    pub enable_mv_traj: bool,
    /// Enable block-adaptive weighted prediction.
    pub enable_bawp: bool,
    /// Enable compound weighted prediction.
    pub enable_cwp: bool,
    /// Allow implicit mask blending.
    pub enable_imp_msk_bld: bool,
    /// Allow filtering within prediction units.
    pub enable_df_sub_pu: bool,
    /// Signal quantizer parameters for TIP output.
    pub enable_tip_explicit_qp: bool,
    /// Optical flow refinement selection from Table 6.5.
    #[wire(values = Av2OpticalFlow)]
    pub enable_opfl_refine: Av2OpticalFlow,
    /// Enable motion vector refinement.
    pub enable_refinemv: bool,
    /// Enable motion refinement for TIP.
    pub enable_tip_refinemv: bool,
    /// Allow block reference updates.
    pub enable_bru: bool,
    /// Enable adaptive motion vector difference coding.
    pub enable_adaptive_mvd: bool,
    /// Derive motion vector difference signs.
    pub enable_mvd_sign_derive: bool,
    /// Enable flexible motion vector resolution.
    pub enable_flex_mvres: bool,
    /// Enable global motion.
    pub enable_global_motion: bool,
    /// Allow abbreviated reference refresh signalling.
    pub enable_short_refresh_frame_flags: bool,
}

impl Av2SequenceInterConfig {
    pub(super) fn parse<B: BitCursor>(
        b: &mut B,
        single: bool,
        mut mark: impl FnMut(super::SequenceBoundary, &B),
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let seq_enabled_motion_modes = {
            let mut modes = [false; MOTION_MODES];
            if !single {
                for (index, mode) in modes.iter_mut().enumerate().skip(INTERINTRA) {
                    *mode = b.scope_indexed(f.motion_mode, index as u32, |b| {
                        b.bit(f.seq_enabled_motion_modes)
                    })?;
                }
            }
            modes
        };
        let seq_frame_motion_modes_present_flag = seq_enabled_motion_modes.contains(&true)
            && b.bit(f.seq_frame_motion_modes_present_flag)?;
        let enable_six_param_warp_delta =
            seq_enabled_motion_modes[DELTAWARP] && b.bit(f.enable_six_param_warp_delta)?;
        let enable_masked_compound = !single && b.bit(f.enable_masked_compound)?;
        let enable_ref_frame_mvs = !single && b.bit(f.enable_ref_frame_mvs)?;
        let reduced_ref_frame_mvs_mode =
            enable_ref_frame_mvs && b.bit(f.reduced_ref_frame_mvs_mode)?;
        let order_hint_bits_minus_1 = if single {
            None
        } else {
            mark(super::SequenceBoundary::OrderHintBits, b);
            Some(b.u8_bits(f.order_hint_bits_minus_1, 4)?)
        };
        let enable_refmvbank = b.bit(f.enable_refmvbank)?;
        let disable_drl_reorder = b.bit(f.disable_drl_reorder)?;
        let constrain_drl_reorder = !disable_drl_reorder && b.bit(f.constrain_drl_reorder)?;
        mark(super::SequenceBoundary::ExplicitFlag, b);
        let explicit_ref_frame_map = !single && b.bit(f.explicit_ref_frame_map)?;
        let num_ref_frames_minus_1 = if !single && b.bit(f.explicit_num_ref_frames)? {
            Some(b.u8_bits(f.num_ref_frames_minus_1, 4)?)
        } else {
            None
        };
        let long_term_frame_id_bits = if single {
            0
        } else {
            b.u8_bits(f.long_term_frame_id_bits, 3)?
        };
        let seq_max_drl_bits_minus_1 = if single {
            0
        } else {
            b.ns(f.seq_max_drl_bits_minus_1, MAX_REF_MV_STACK_SIZE - 1)? as u8
        };
        let allow_frame_max_drl_bits = !single && b.bit(f.allow_frame_max_drl_bits)?;
        let seq_max_bvp_drl_bits_minus_1 =
            b.ns(f.seq_max_bvp_drl_bits_minus_1, MAX_REF_BV_STACK_SIZE - 1)? as u8;
        let allow_frame_max_bvp_drl_bits = b.bit(f.allow_frame_max_bvp_drl_bits)?;
        let num_same_ref_compound = if single {
            0
        } else {
            b.u8_bits(f.num_same_ref_compound, 2)?
        };
        let enable_tip = !single && b.bit(f.enable_tip)?;
        let disable_tip_output = enable_tip && b.bit(f.disable_tip_output)?;
        let enable_tip_hole_fill = enable_tip && b.bit(f.enable_tip_hole_fill)?;
        let enable_mv_traj = !single && b.bit(f.enable_mv_traj)?;
        let enable_bawp = b.bit(f.enable_bawp)?;
        let enable_cwp = !single && b.bit(f.enable_cwp)?;
        let enable_imp_msk_bld = !single && b.bit(f.enable_imp_msk_bld)?;
        let enable_df_sub_pu = !single && b.bit(f.enable_df_sub_pu)?;
        mark(super::SequenceBoundary::TipExplicitQp, b);
        let enable_tip_explicit_qp = enable_tip
            && !disable_tip_output
            && enable_df_sub_pu
            && b.bit(f.enable_tip_explicit_qp)?;
        let enable_opfl_refine = if single {
            Av2OpticalFlow::None
        } else {
            b.try_map_bits(f.enable_opfl_refine, 2, |v| {
                Av2OpticalFlow::try_from(v as u8)
            })?
        };
        let enable_refinemv = !single && b.bit(f.enable_refinemv)?;
        let enable_tip_refinemv = enable_tip
            && (enable_opfl_refine != Av2OpticalFlow::None || enable_refinemv)
            && b.bit(f.enable_tip_refinemv)?;
        let enable_bru = !single && b.bit(f.enable_bru)?;
        let enable_adaptive_mvd = !single && b.bit(f.enable_adaptive_mvd)?;
        let enable_mvd_sign_derive = !single && b.bit(f.enable_mvd_sign_derive)?;
        let enable_flex_mvres = !single && b.bit(f.enable_flex_mvres)?;
        let enable_global_motion = !single && b.bit(f.enable_global_motion)?;
        mark(super::SequenceBoundary::ShortRefresh, b);
        let enable_short_refresh_frame_flags =
            !single && b.bit(f.enable_short_refresh_frame_flags)?;
        Ok(Self {
            seq_enabled_motion_modes,
            seq_frame_motion_modes_present_flag,
            enable_six_param_warp_delta,
            enable_masked_compound,
            enable_ref_frame_mvs,
            reduced_ref_frame_mvs_mode,
            order_hint_bits_minus_1,
            enable_refmvbank,
            disable_drl_reorder,
            constrain_drl_reorder,
            explicit_ref_frame_map,
            num_ref_frames_minus_1,
            long_term_frame_id_bits,
            seq_max_drl_bits_minus_1,
            allow_frame_max_drl_bits,
            seq_max_bvp_drl_bits_minus_1,
            allow_frame_max_bvp_drl_bits,
            num_same_ref_compound,
            enable_tip,
            disable_tip_output,
            enable_tip_hole_fill,
            enable_mv_traj,
            enable_bawp,
            enable_cwp,
            enable_imp_msk_bld,
            enable_df_sub_pu,
            enable_tip_explicit_qp,
            enable_opfl_refine,
            enable_refinemv,
            enable_tip_refinemv,
            enable_bru,
            enable_adaptive_mvd,
            enable_mvd_sign_derive,
            enable_flex_mvres,
            enable_global_motion,
            enable_short_refresh_frame_flags,
        })
    }
}

/// Screen content selection. Absent force values delegate the choice to each frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sequence_scc_config", spec = media_standards::AV2, syntax = "5.4.7", semantics = "6.4.7")]
#[wire_transient(
    seq_choose_screen_content_tools,
    doc = "Delegate the screen-content choice to the frame."
)]
#[wire_transient(
    seq_choose_integer_mv,
    doc = "Delegate the integer motion vector choice to the frame."
)]
pub struct Av2SequenceSccConfig {
    /// Forced screen content tool setting when present.
    pub seq_force_screen_content_tools: Option<bool>,
    /// Forced integer motion vector setting when present.
    pub seq_force_integer_mv: Option<bool>,
}

impl Av2SequenceSccConfig {
    pub(super) fn parse<B: BitCursor>(b: &mut B, single: bool) -> Av2CodecResult<Self> {
        let f = Self::F;
        let seq_force_screen_content_tools =
            if single || b.bit(f.seq_choose_screen_content_tools)? {
                None
            } else {
                Some(b.bit(f.seq_force_screen_content_tools)?)
            };
        let seq_force_integer_mv = if single
            || seq_force_screen_content_tools == Some(false)
            || b.bit(f.seq_choose_integer_mv)?
        {
            None
        } else {
            Some(b.bit(f.seq_force_integer_mv)?)
        };
        Ok(Self {
            seq_force_screen_content_tools,
            seq_force_integer_mv,
        })
    }
}

/// Transform, quantization and entropy coding settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sequence_transform_quant_entropy_config", spec = media_standards::AV2, syntax = "5.4.8", semantics = "6.4.8")]
pub struct Av2SequenceTransformQuantEntropyConfig {
    /// Enable forward skip coding.
    pub enable_fsc: bool,
    /// Allow intra identity transforms.
    pub enable_idtx_intra: bool,
    /// Enable intra secondary transforms.
    pub enable_intra_ist: bool,
    /// Enable inter secondary transforms.
    pub enable_inter_ist: bool,
    /// Limit chroma to the DCT.
    pub enable_chroma_dctonly: bool,
    /// Enable directional transforms for inter prediction.
    pub enable_inter_ddt: bool,
    /// Use the reduced transform partition set.
    pub reduced_tx_part_set: bool,
    /// Enable cross-component transforms.
    pub enable_cctx: bool,
    /// Enable trellis-coded quantization.
    pub enable_tcq: bool,
    /// Allow per-frame selection of trellis-coded quantization.
    pub choose_tcq_per_frame: bool,
    /// Enable coefficient parity hiding.
    pub enable_parity_hiding: bool,
    /// Allow probability distribution averaging.
    pub enable_avg_cdf: bool,
    /// Select the averaging type when averaging is active.
    pub avg_cdf_type: bool,
    /// Use independent U and V quantizer offsets.
    pub separate_uv_delta_q: bool,
    /// Use a common quantizer for AC and DC coefficients.
    pub equal_ac_dc_q: bool,
    /// Raw five-bit luma DC quantizer offset.
    pub base_y_dc_delta_q: Option<u8>,
    /// Permit frame-level luma DC quantizer offsets.
    pub y_dc_delta_q_enabled: bool,
    /// Raw five-bit chroma DC quantizer offset.
    pub base_uv_dc_delta_q: Option<u8>,
    /// Permit frame-level chroma DC quantizer offsets.
    pub uv_dc_delta_q_enabled: bool,
    /// Raw five-bit chroma AC quantizer offset.
    pub base_uv_ac_delta_q: Option<u8>,
    /// Permit frame-level chroma AC quantizer offsets.
    pub uv_ac_delta_q_enabled: bool,
}

impl Av2SequenceTransformQuantEntropyConfig {
    pub(crate) const BASE_BITS: u32 = 5;
    // §5.4.8 DELTA_DCQUANT_MIN = 2^(5-2) - 2^5 + 1.
    pub(crate) const ZERO_BASE: u8 = 23;

    pub(crate) fn base_delta(raw: Option<u8>) -> i16 {
        raw.map_or(0, |v| i16::from(v) - i16::from(Self::ZERO_BASE))
    }

    pub(super) fn parse<B: BitCursor>(
        b: &mut B,
        mono: bool,
        single: bool,
        mut mark: impl FnMut(super::SequenceBoundary, &B),
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let enable_fsc = b.bit(f.enable_fsc)?;
        let enable_idtx_intra = enable_fsc || b.bit(f.enable_idtx_intra)?;
        let enable_intra_ist = b.bit(f.enable_intra_ist)?;
        let enable_inter_ist = b.bit(f.enable_inter_ist)?;
        let enable_chroma_dctonly = !mono && b.bit(f.enable_chroma_dctonly)?;
        let enable_inter_ddt = !single && b.bit(f.enable_inter_ddt)?;
        let reduced_tx_part_set = b.bit(f.reduced_tx_part_set)?;
        let enable_cctx = !mono && b.bit(f.enable_cctx)?;
        let enable_tcq = b.bit(f.enable_tcq)?;
        let choose_tcq_per_frame = enable_tcq && !single && b.bit(f.choose_tcq_per_frame)?;
        let enable_parity_hiding =
            (!enable_tcq || choose_tcq_per_frame) && b.bit(f.enable_parity_hiding)?;
        let enable_avg_cdf = single || b.bit(f.enable_avg_cdf)?;
        let avg_cdf_type = single || (enable_avg_cdf && b.bit(f.avg_cdf_type)?);
        let separate_uv_delta_q = !mono && b.bit(f.separate_uv_delta_q)?;
        mark(super::SequenceBoundary::QuantizationStart, b);
        let equal_ac_dc_q = b.bit(f.equal_ac_dc_q)?;
        let base_y_dc_delta_q = if equal_ac_dc_q {
            None
        } else {
            Some(b.u8_bits(f.base_y_dc_delta_q, Self::BASE_BITS)?)
        };
        let y_dc_delta_q_enabled = !equal_ac_dc_q && b.bit(f.y_dc_delta_q_enabled)?;
        let base_uv_dc_delta_q = if mono || equal_ac_dc_q {
            None
        } else {
            Some(b.u8_bits(f.base_uv_dc_delta_q, Self::BASE_BITS)?)
        };
        let uv_dc_delta_q_enabled = !mono && !equal_ac_dc_q && b.bit(f.uv_dc_delta_q_enabled)?;
        let base_uv_ac_delta_q = if mono {
            None
        } else {
            Some(b.u8_bits(f.base_uv_ac_delta_q, Self::BASE_BITS)?)
        };
        let uv_ac_delta_q_enabled = !mono && b.bit(f.uv_ac_delta_q_enabled)?;
        mark(super::SequenceBoundary::QuantizationEnd, b);
        Ok(Self {
            enable_fsc,
            enable_idtx_intra,
            enable_intra_ist,
            enable_inter_ist,
            enable_chroma_dctonly,
            enable_inter_ddt,
            reduced_tx_part_set,
            enable_cctx,
            enable_tcq,
            choose_tcq_per_frame,
            enable_parity_hiding,
            enable_avg_cdf,
            avg_cdf_type,
            separate_uv_delta_q,
            equal_ac_dc_q,
            base_y_dc_delta_q,
            y_dc_delta_q_enabled,
            base_uv_dc_delta_q,
            uv_dc_delta_q_enabled,
            base_uv_ac_delta_q,
            uv_ac_delta_q_enabled,
        })
    }
}
