//! Inter-picture motion controls and temporal interpolation (§5.18.2).
use wire_codec::{BitCursor, InspectLabel, SyntaxValue, WireSchema};

use super::{
    Av2Subexp, ReferencePicture,
    codes::index,
    references::{FrameReferences, RESTRICTED_OH},
};
use crate::{
    errors::{Av2CodecError, Av2CodecResult},
    obu::Av2ObuType as Kind,
    seq::{Av2OpticalFlow, Av2SequenceHeader, INTERINTRA, MAX_REF_MV_STACK_SIZE, MOTION_MODES},
};

/// Interpolation filter selected for a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "av2.interpolation_filter", spec = media_standards::AV2, clause = "6.17.5.1")]
#[repr(u8)]
pub enum Av2InterpolationFilter {
    #[inspect(label = "EIGHTTAP")]
    EightTap = 0,
    #[inspect(label = "EIGHTTAP_SMOOTH")]
    Smooth = 1,
    #[inspect(label = "EIGHTTAP_SHARP")]
    Sharp = 2,
    #[inspect(label = "BILINEAR")]
    Bilinear = 3,
    #[inspect(label = "SWITCHABLE")]
    Switchable = 4,
}

impl TryFrom<u8> for Av2InterpolationFilter {
    type Error = Av2CodecError;

    fn try_from(raw: u8) -> Av2CodecResult<Self> {
        match raw {
            0 => Ok(Self::EightTap),
            1 => Ok(Self::Smooth),
            2 => Ok(Self::Sharp),
            3 => Ok(Self::Bilinear),
            4 => Ok(Self::Switchable),
            _ => Err(Av2CodecError::invalid("interpolation_filter", raw)),
        }
    }
}

impl From<Av2InterpolationFilter> for u8 {
    fn from(value: Av2InterpolationFilter) -> Self {
        value as u8
    }
}

/// Controls present only for pictures with motion-coded blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_motion", spec = media_standards::AV2, syntax = "5.18.2", semantics = "6.17.2")]
#[wire_transient(change_drl, domain = Flag, doc = "Presence of a frame-local DRL override.")]
#[wire_transient(
    is_filter_switchable,
    domain = Flag,
    syntax = "5.18.5.1",
    doc = "The interpolation filter is signalled for each block."
)]
#[wire_scope(motion_mode, doc = "One motion mode enabled at sequence level.")]
pub struct Av2Motion {
    /// Raw index in the domain excluding the sequence DRL setting.
    #[wire(domain = Contextual)]
    pub max_drl_bits_minus_1: Option<u8>,
    /// Select quarter-pel precision. Absent when only integer motion is allowed.
    #[wire(domain = Flag)]
    pub use_qtr_precision_mv: Option<bool>,
    /// Select eighth-pel in place of half-pel motion.
    #[wire(domain = Flag)]
    pub allow_high_precision_mv: Option<bool>,
    /// Frame filter, or per-block switching.
    #[wire(syntax = "5.18.5.1", semantics = "6.17.5.1", values = Av2InterpolationFilter)]
    pub interpolation_filter: Av2InterpolationFilter,
    /// Enabled motion modes, including those inferred from the sequence.
    #[wire(domain = Flag)]
    pub frame_enabled_motion_modes: [bool; MOTION_MODES],
}

impl Av2Motion {
    pub(super) fn parse<B: BitCursor>(
        b: &mut B,
        seq: &Av2SequenceHeader,
        integer: bool,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let inter = &seq.sequence_inter_config;
        let max_drl_bits_minus_1 = if inter.allow_frame_max_drl_bits && b.bit(f.change_drl)? {
            Some(b.ns(f.max_drl_bits_minus_1, MAX_REF_MV_STACK_SIZE - 2)? as u8)
        } else {
            None
        };
        let use_qtr_precision_mv = (!integer)
            .then(|| b.bit(f.use_qtr_precision_mv))
            .transpose()?;
        let allow_high_precision_mv = (use_qtr_precision_mv == Some(false))
            .then(|| b.bit(f.allow_high_precision_mv))
            .transpose()?;
        let interpolation_filter = if b.bit(f.is_filter_switchable)? {
            Av2InterpolationFilter::Switchable
        } else {
            Av2InterpolationFilter::try_from(b.u8_bits(f.interpolation_filter, 2)?)?
        };
        let mut frame_enabled_motion_modes = inter.seq_enabled_motion_modes;
        if inter.seq_frame_motion_modes_present_flag {
            for (i, enabled) in frame_enabled_motion_modes
                .iter_mut()
                .enumerate()
                .skip(INTERINTRA)
            {
                if *enabled {
                    *enabled = b.scope_indexed(f.motion_mode, i as u32, |b| {
                        b.bit(f.frame_enabled_motion_modes)
                    })?;
                }
            }
        }
        Ok(Self {
            max_drl_bits_minus_1,
            use_qtr_precision_mv,
            allow_high_precision_mv,
            interpolation_filter,
            frame_enabled_motion_modes,
        })
    }
}

/// TIP motion vector syntax. Magnitude fields are omitted together for zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_tip_motion", spec = media_standards::AV2, syntax = "5.18.2", semantics = "6.17.2")]
#[wire_transient(tip_mv_zero, domain = Flag, doc = "The global motion vector is inferred to be zero.")]
pub struct Av2TipMotion {
    /// Absolute vertical component.
    #[wire(domain = Numeric)]
    pub tip_mv_row: Option<u8>,
    /// Absolute horizontal component.
    #[wire(domain = Numeric)]
    pub tip_mv_col: Option<u8>,
    /// Sign of a nonzero vertical component.
    #[wire(domain = Flag)]
    pub tip_mv_row_sign: Option<bool>,
    /// Sign of a nonzero horizontal component.
    #[wire(domain = Flag)]
    pub tip_mv_col_sign: Option<bool>,
    /// Select sharp interpolation.
    #[wire(domain = Flag)]
    pub tip_sharp: bool,
    /// Choose ordinary over smooth interpolation when sharp is disabled.
    #[wire(domain = Flag)]
    pub tip_regular: Option<bool>,
}

impl Av2TipMotion {
    fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        let zero = b.bit(f.tip_mv_zero)?;
        let tip_mv_row = (!zero).then(|| b.u8_bits(f.tip_mv_row, 4)).transpose()?;
        let tip_mv_col = (!zero).then(|| b.u8_bits(f.tip_mv_col, 4)).transpose()?;
        let tip_mv_row_sign = (tip_mv_row.unwrap_or_default() != 0)
            .then(|| b.bit(f.tip_mv_row_sign))
            .transpose()?;
        let tip_mv_col_sign = (tip_mv_col.unwrap_or_default() != 0)
            .then(|| b.bit(f.tip_mv_col_sign))
            .transpose()?;
        let tip_sharp = b.bit(f.tip_sharp)?;
        let tip_regular = (!tip_sharp).then(|| b.bit(f.tip_regular)).transpose()?;
        Ok(Self {
            tip_mv_row,
            tip_mv_col,
            tip_mv_row_sign,
            tip_mv_col_sign,
            tip_sharp,
            tip_regular,
        })
    }
}

wire_codec::value_table! {
    TipWeightingFactor, "av2.tip_global_wtd_index", media_standards::AV2, "7.13.3.1",
    [
        (Exact(0), Assigned, "8", "TIP weighting factor for the two reference pictures."),
        (Exact(1), Assigned, "12", "TIP weighting factor for the two reference pictures."),
        (Exact(2), Assigned, "16", "TIP weighting factor for the two reference pictures."),
        (Exact(3), Assigned, "18", "TIP weighting factor for the two reference pictures."),
        (Exact(4), Assigned, "20", "TIP weighting factor for the two reference pictures."),
        (Exact(5), Assigned, "4", "TIP weighting factor for the two reference pictures."),
        (Exact(6), Assigned, "6", "TIP weighting factor for the two reference pictures."),
        (Exact(7), Assigned, "-4", "TIP weighting factor for the two reference pictures."),
    ]
}

/// Reference-picture motion, backwards updates and temporal interpolation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_prediction", spec = media_standards::AV2, syntax = "5.18.2", semantics = "6.17.2")]
#[wire_transient(use_bru, domain = Flag, doc = "A backwards reference update is present.")]
#[wire_computed(
    closest_past,
    domain = Numeric,
    semantics = "7.9.1",
    doc = "First TIP reference position in the prediction list."
)]
#[wire_computed(
    closest_future,
    domain = Numeric,
    semantics = "7.9.1",
    doc = "Second TIP reference position, also in the past for extrapolation."
)]
#[wire_transient(
    opfl_refine_all,
    domain = Flag,
    syntax = "5.18.3.2",
    doc = "Disambiguate full optical flow refinement from no refinement."
)]
pub struct Av2Prediction {
    /// Position in the reference list targeted by the backwards update.
    #[wire(domain = Numeric)]
    pub bru_ref: Option<u8>,
    /// Whole frame is inactive and carries no tile payload.
    #[wire(domain = Flag)]
    pub bru_inactive: bool,
    /// Use temporal motion vector prediction.
    #[wire(domain = Flag)]
    pub use_ref_frame_mvs: bool,
    /// Step size minus one for temporal motion vector prediction.
    #[wire(domain = Numeric)]
    pub tmvp_sample_step_minus_1: Option<bool>,
    /// Use TIP as a reference. A TIP output is identified by its OBU type.
    #[wire(domain = Flag)]
    pub tip_frame_mode: bool,
    /// ClosestPast and ClosestFuture after motion field estimation, as
    /// positions in the reference list. Both can refer to earlier pictures.
    #[wire(skip)]
    pub tip_reference_pair: Option<[u8; 2]>,
    /// The coded flag selects switchable refinement. Otherwise opfl_refine_all resolves the mode.
    #[wire(syntax = "5.18.3.2", semantics = "6.17.3.1", domain = Flag)]
    pub opfl_refine_type: Av2OpticalFlow,
    /// Enable interpolation of unpopulated motion-field positions.
    #[wire(domain = Flag)]
    pub allow_tip_hole_fill: bool,
    /// Explicit TIP weighting index, absent for equal weights or disabled TIP.
    #[wire(values = TipWeightingFactor)]
    pub tip_global_wtd_index: Option<u8>,
    /// Global motion and filter selection for a TIP output.
    #[wire(domain = Structure)]
    pub tip_motion: Option<Av2TipMotion>,
}

impl Av2Prediction {
    pub(super) fn parse<B: BitCursor>(
        b: &mut B,
        seq: &Av2SequenceHeader,
        kind: Kind,
        refs: &FrameReferences,
        immediate: bool,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let inter = &seq.sequence_inter_config;
        let switch = matches!(kind, Kind::Switch | Kind::RasFrame);
        let bridge = kind == Kind::BridgeFrame;
        let output = kind.is_tip_frame();
        let count = refs.pictures.len();
        let use_bru = inter.enable_bru
            && !switch
            && !bridge
            && !output
            && b.try_map_bit(f.use_bru, |v| {
                if v && (!immediate || count == 0 || refs.order_hint < refs.max_order_hint) {
                    return Err(Av2CodecError::invalid("use_bru", v));
                }
                Ok(v)
            })?;
        let bru_ref = if use_bru {
            let pos = index(b, f.bru_ref, count)?;
            if !refs.valid_bru(pos) {
                let field = if count == 1 { f.use_bru } else { f.bru_ref };
                return Err(b.field_error(field, Av2CodecError::invalid("bru_ref", pos)));
            }
            Some(pos)
        } else {
            None
        };
        let bru_inactive = use_bru && b.bit(f.bru_inactive)?;
        let use_ref_frame_mvs = !switch
            && inter.enable_ref_frame_mvs
            && !bridge
            && !bru_inactive
            && b.try_map_bit(f.use_ref_frame_mvs, |v| {
                if output && (!v || count < 2) {
                    return Err(Av2CodecError::invalid("use_ref_frame_mvs", v));
                }
                Ok(v)
            })?;
        let tmvp_sample_step_minus_1 =
            (use_ref_frame_mvs && count > 1 && seq.frame_superblock_size(false) != 64)
                .then(|| b.bit(f.tmvp_sample_step_minus_1))
                .transpose()?;
        let tip = inter.enable_tip && use_ref_frame_mvs && count >= 2;
        if output && !tip {
            return Err(Av2CodecError::invalid("tip_frame_mode", kind.as_u8()));
        }
        let tip_frame_mode = tip && !output && b.bit(f.tip_frame_mode)?;
        let pair = if tip_frame_mode || output {
            Some(refs.tip_pair().ok_or_else(|| {
                let field = if output {
                    f.use_ref_frame_mvs
                } else {
                    f.tip_frame_mode
                };
                b.field_error(
                    field,
                    Av2CodecError::invalid("tip_reference_pair", count as u64),
                )
            })?)
        } else {
            None
        };
        let opfl_refine_type = if bridge || bru_inactive {
            Av2OpticalFlow::None
        } else if output {
            if !inter.enable_tip_refinemv || inter.enable_opfl_refine == Av2OpticalFlow::None {
                Av2OpticalFlow::None
            } else {
                Av2OpticalFlow::All
            }
        } else if inter.enable_opfl_refine == Av2OpticalFlow::Auto {
            if b.bit(f.opfl_refine_type)? {
                Av2OpticalFlow::Switchable
            } else if b.bit(f.opfl_refine_all)? {
                Av2OpticalFlow::All
            } else {
                Av2OpticalFlow::None
            }
        } else {
            inter.enable_opfl_refine
        };
        let enabled = pair.is_some();
        let allow_tip_hole_fill =
            enabled && inter.enable_tip_hole_fill && b.bit(f.allow_tip_hole_fill)?;
        let equal_weight = inter.enable_tip_refinemv
            && pair.as_ref().is_some_and(|p| p.has_both_sides)
            && (opfl_refine_type != Av2OpticalFlow::None || inter.enable_refinemv);
        let tip_global_wtd_index = (enabled && !equal_weight)
            .then(|| b.u8_bits(f.tip_global_wtd_index, 3))
            .transpose()?;
        let tip_motion = output
            .then(|| b.scope(f.tip_motion, Av2TipMotion::parse))
            .transpose()?;
        let tip_reference_pair = pair.map(|p| p.positions);
        if let Some([first, second]) = tip_reference_pair {
            b.computed(f.closest_past, || (SyntaxValue::UInt(first.into()), None));
            b.computed(f.closest_future, || {
                (SyntaxValue::UInt(second.into()), None)
            });
        }
        Ok(Self {
            bru_ref,
            bru_inactive,
            use_ref_frame_mvs,
            tmvp_sample_step_minus_1,
            tip_frame_mode,
            tip_reference_pair,
            opfl_refine_type,
            allow_tip_hole_fill,
            tip_global_wtd_index,
            tip_motion,
        })
    }
}

/// Output-only temporal interpolation filter selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_tip_filter", spec = media_standards::AV2, syntax = "5.18.2", semantics = "6.17.2")]
pub struct Av2TipFilter {
    /// Enable filtering across prediction sub-block edges.
    #[wire(domain = Flag)]
    pub allow_df_sub_pu: bool,
    /// Deblock this TIP output using tile_info parameters.
    #[wire(domain = Flag)]
    pub apply_deblocking_filter_tip: bool,
}

impl Av2TipFilter {
    pub(super) fn parse<B: BitCursor>(b: &mut B, seq: &Av2SequenceHeader) -> Av2CodecResult<Self> {
        let f = Self::F;
        let allow_df_sub_pu =
            seq.sequence_inter_config.enable_df_sub_pu && b.bit(f.allow_df_sub_pu)?;
        let apply_deblocking_filter_tip =
            allow_df_sub_pu && b.bit(f.apply_deblocking_filter_tip)?;
        Ok(Self {
            allow_df_sub_pu,
            apply_deblocking_filter_tip,
        })
    }
}

/// Coded parameter differences for one non-identity global motion model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_global_model", spec = media_standards::AV2, syntax = "5.18.9.1", semantics = "6.17.9.1")]
pub struct Av2GlobalModel {
    /// Rotation and zoom only, with implicit fourth and fifth parameters.
    #[wire(domain = Flag)]
    pub is_rot_zoom: bool,
    /// Subexponential symbols in model index order before predictor recentering.
    #[wire(syntax = "5.18.9.2", semantics = "6.17.9.2", domain = Structure)]
    pub parameters: [Option<Av2Subexp>; 6],
}

impl Av2GlobalModel {
    pub(crate) const fn parameter_max(index: usize) -> u32 {
        const GM_ALPHA_MAX: u32 = (1 << 9) - 1;
        const GM_TRANS_MAX: u32 = (1 << 14) - 1;
        if index < 2 {
            GM_TRANS_MAX
        } else {
            GM_ALPHA_MAX
        }
    }

    fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        let is_rot_zoom = b.bit(f.is_rot_zoom)?;
        let mut parameters = [None; 6];
        for i in [2, 3, 4, 5, 0, 1] {
            if is_rot_zoom && i >= 4 {
                continue;
            }
            let max = Self::parameter_max(i);
            parameters[i] = Some(b.scope_indexed(f.parameters, i as u32, |b| {
                Av2Subexp::parse(b, 2 * max + 1, 3)
            })?);
        }
        Ok(Self {
            is_rot_zoom,
            parameters,
        })
    }
}

/// Reference selection and coded global motion models, one entry per reference.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_global_motion", spec = media_standards::AV2, syntax = "5.18.9.1", semantics = "6.17.9.1")]
#[wire_scope(reference, doc = "One reference with nonzero distance.")]
#[wire_transient(is_global, domain = Flag, doc = "Use a non-identity global model.")]
pub struct Av2GlobalMotion {
    /// Predictor reference. The number of references selects the default model.
    #[wire(domain = Contextual)]
    pub our_ref: u8,
    /// Predictor model index within the selected reference.
    #[wire(domain = Numeric)]
    pub their_ref: Option<u8>,
    /// Models by reference position. None represents the identity transform.
    #[wire(domain = Structure)]
    pub models: Vec<Option<Av2GlobalModel>>,
}

impl Av2GlobalMotion {
    pub(super) fn parse<B: BitCursor>(
        b: &mut B,
        refs: &[ReferencePicture],
        order_hint: i32,
        switch: bool,
        mut before_model: impl FnMut(usize, &B),
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let our_ref = if switch || refs.is_empty() {
            refs.len() as u8
        } else {
            b.ns(f.our_ref, refs.len() as u32 + 1)? as u8
        };
        let predictor = refs.get(usize::from(our_ref));
        if predictor.is_some_and(|p| p.order_hint == RESTRICTED_OH) {
            return Err(b.field_error(f.our_ref, Av2CodecError::invalid("our_ref", our_ref)));
        }
        let their_ref = match predictor.map(|p| p.ref_count) {
            None | Some(0) => None,
            Some(1) => Some(0),
            Some(n) => Some(b.ns(f.their_ref, u32::from(n))? as u8),
        };
        if let (Some(p), Some(index)) = (predictor, their_ref)
            && p.restricted_refs & (1 << index) != 0
        {
            let field = if p.ref_count == 1 {
                f.our_ref
            } else {
                f.their_ref
            };
            return Err(b.field_error(field, Av2CodecError::invalid("their_ref", index)));
        }
        let mut models = vec![None; refs.len()];
        for (i, reference) in refs.iter().enumerate() {
            before_model(i, b);
            if reference.order_hint != order_hint && reference.order_hint != RESTRICTED_OH {
                models[i] = b.scope_indexed(f.reference, i as u32, |b| {
                    b.bit(f.is_global)?
                        .then(|| b.scope(f.models, Av2GlobalModel::parse))
                        .transpose()
                })?;
            }
        }
        Ok(Self {
            our_ref,
            their_ref,
            models,
        })
    }
}
