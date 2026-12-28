//! Contextual frame headers, reference selection and tile group boundaries (§5.18.2).
//! The input to this inspection is the payload of one frame-bearing OBU.

use wire_codec::{
    BitCursor, BitRead, ByteCursor, FieldSpec, StructSchema, SyntaxValue, WireCodecError,
    WireInspectWith, WireSchema,
};

use super::{
    Av2FrameHeaderPrefix, Av2FrameParameters, Av2FrameTools, Av2GlobalModel, Av2GlobalMotion,
    Av2IntraHeader, Av2Motion, Av2MultiFrameHeader, Av2Prediction, Av2Quantization,
    Av2ReferenceState, Av2TileGroup, Av2TipFilter, FrameToolsInput,
    group::MAX_HEADER_BYTES,
    key::SwitchControl,
    quantization::ReferenceQuantization,
    references::{FrameReferences, RESTRICTED_OH, ReferenceView},
};
use crate::{
    errors::{Av2CodecError, Av2CodecResult},
    obu::{Av2Obu, Av2ObuHeader, Av2ObuType},
    seq::{Av2ChromaFormat, Av2SequenceHeader, Av2TileInfo, DELTAWARP},
};

/// Immutable source records for a single frame-header inspection. The sequence
/// is the one selected directly or through the referenced multi-frame header.
#[derive(Debug, Clone, Copy)]
pub struct Av2FrameContext<'a> {
    pub header: Av2ObuHeader,
    pub references: Option<&'a Av2ReferenceState>,
    pub first_picture_in_tu: bool,
    pub sequence: &'a Av2Obu,
    pub multi_frame: Option<&'a Av2Obu>,
}

/// Output *signalling*. This neither runs the reference buffer process nor assigns a PTS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Av2Output {
    /// Queue this frame immediately after decoding.
    Immediate,
    /// Queue via output_frame_buffers, potentially at a later decoding instant.
    Implicit,
    /// This decode has no output. A later SEF could still request the picture.
    NotOutput,
    /// Display a reference slot. No new picture is decoded by this instruction.
    ShowExisting,
}

/// Original switch-frame boundaries. Prediction begins at a payload
/// offset. The inferred controls are located from the end of the
/// header, including any variable-length global motion and grain syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SwitchHeader {
    pub(crate) prediction_bit: u16,
    pub(crate) wiener: [Option<SwitchWiener>; 3],
    pub(crate) ccso_from_end: [Option<u16>; 3],
    pub(crate) skip_from_end: u16,
}

/// A switch never predicts from another frame's Wiener bank. The backend
/// sees the active reference banks even after an explicit temporal flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SwitchWiener {
    pub(crate) temporal_from_end: u16,
    pub(crate) start_from_end: u16,
    pub(crate) end_from_end: u16,
    pub(crate) reference_classes: u8,
}

/// Original quantization_params() boundary for a TIP output and the
/// §5.18.2 base index the same pair would imply without the override.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExplicitTipQuantization {
    pub(crate) start_from_end: u16,
    pub(crate) width: u16,
    pub(crate) inferred_base_q_idx: u16,
    pub(crate) inferred_primary: Option<u8>,
}

/// A switch reference is excluded from primary selection (§5.18.2) and
/// has no outgoing edges during motion-field sorting (§7.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SwitchReference {
    pub(crate) primary_bit: u16,
    pub(crate) motion_field_compatible: bool,
}

/// Frame syntax resolved against an immutable sequence and any reference inputs.
/// Entropy-coded tile bytes are delimited separately from header syntax.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_frame_info", spec = media_standards::AV2, syntax = "5.18.2", semantics = "6.17.2")]
#[wire_scope(
    frame_header_info,
    doc = "Context-dependent portion of the frame-bearing OBU."
)]
#[wire_scope(reference, doc = "One required long-term reference.")]
#[wire_scope(
    derived_reference,
    syntax = "7.7",
    doc = "One reference chosen by implicit mapping."
)]
#[wire_computed(
    derived_ref_frame_idx,
    doc = "Reference slot selected by implicit mapping.",
    semantics = "7.7"
)]
#[wire_computed(
    resolved_order_hint,
    doc = "Display order hint after wraparound or inheritance."
)]
#[wire_computed(
    resolved_refresh_flags,
    doc = "Effective mask, including the inferred and short forms."
)]
#[wire_computed(
    effective_primary_ref_frame,
    doc = "Selected primary prediction reference."
)]
#[wire_computed(
    inherited_tip_base_q_idx,
    doc = "Rounded mean of the two TIP references' base quantizer indices."
)]
#[wire_computed(
    inherited_tip_delta_q_u_ac,
    doc = "Rounded mean of the two TIP references' U AC deltas."
)]
#[wire_computed(
    inherited_tip_delta_q_v_ac,
    doc = "Rounded mean of the two TIP references' V AC deltas."
)]
#[wire_transient(
    use_global_motion,
    syntax = "5.18.9.1",
    doc = "Global motion parameters follow."
)]
#[wire_transient(num_key_ref_frames, doc = "Number of long-term reference identifiers.")]
#[wire_transient(derive_sef_order_hint, doc = "True when sef_order_hint is absent.")]
#[wire_transient(
    apply_grain,
    syntax = "5.18.10.1",
    doc = "Presence of a film-grain reference for an output picture."
)]
pub struct Av2FrameInfo {
    /// Group boundary and configuration references, including any repeated header.
    pub prefix: Av2FrameHeaderPrefix,
    /// Bridge reference slot.
    pub bridge_frame_ref_idx: Option<u8>,
    /// Slot selected by a show-existing-frame instruction.
    pub frame_to_show_map_idx: Option<u8>,
    /// Explicit SEF order hint. Absent when inherited from the reference slot.
    pub sef_order_hint: Option<u16>,
    /// Restrict the available reference frames for a switch or RAS frame.
    pub restricted_prediction_switch: Option<bool>,
    /// Select inter or intra-only coding in a regular or leading tile group.
    pub frame_is_inter: Option<bool>,
    /// Long-term key frame ID plus one. Zero means no assigned ID.
    pub long_term_id_plus_1: Option<u8>,
    /// Referenced long-term frames, in signalled order.
    pub ref_long_term_id: Vec<u8>,
    /// Effective immediate output flag, including inferred values.
    pub immediate_output_frame: bool,
    /// Effective implicit output flag, including inferred values.
    pub implicit_output_frame: bool,
    /// Whether this picture overrides sequence or multi-frame dimensions.
    /// Absent on SEF and bridge instructions.
    pub frame_size_override_flag: Option<bool>,
    /// Low-order bits of the signalled display hint, not a timestamp.
    pub order_hint: Option<u16>,
    /// Refresh, explicit reference slots and picture dimensions for a coded frame.
    pub parameters: Option<Av2FrameParameters>,
    /// Reference prediction and temporal interpolation.
    pub prediction: Option<Av2Prediction>,
    /// Screen-content parameters and intra block copy on frames with coded tiles.
    pub intra: Option<Av2IntraHeader>,
    /// Motion controls for pictures with inter-coded blocks.
    pub motion: Option<Av2Motion>,
    /// Deblocking selection for a TIP output.
    pub tip_filter: Option<Av2TipFilter>,
    /// Disable CDF updates while decoding this frame.
    pub disable_cdf_update: Option<bool>,
    /// Frame-local or inherited tile configuration.
    pub tile_info: Option<Av2TileInfo>,
    /// Quantizer indices and deltas for the current frame.
    pub quantization: Option<Av2Quantization>,
    /// Segment, filter and transform syntax.
    pub tools: Option<Box<Av2FrameTools>>,
    /// Frame-level global motion model syntax.
    #[wire(syntax = "5.18.9.1", semantics = "6.17.9.1")]
    pub global_motion: Option<Av2GlobalMotion>,
    /// Tile groups in transmission order, each with its own OBU byte domain.
    #[wire(syntax = "5.19", semantics = "6.18")]
    pub tile_groups: Vec<Av2TileGroup>,
    #[wire(skip)]
    header_bits: Option<u32>,
    // Distance from the end of tile_info() to the end of frame_header()
    // and width of the immediately following quantization_params().
    #[wire(skip)]
    pub(crate) coded_quantization_bits: Option<(u16, u16)>,
    // Origin of reuse_tile_info, including when inferred by a fixed grid.
    // Ineligible grids have no reuse decision at this position.
    #[wire(skip)]
    pub(crate) tile_reuse_from_end: Option<u16>,
    #[wire(skip)]
    pub(crate) explicit_tip_q: Option<ExplicitTipQuantization>,
    // Distance to the TIP tile_info() and its width. The preceding bit
    // enables §7.16 and the following grain syntax must stay intact.
    #[wire(skip)]
    pub(crate) tip_tile_bits: Option<(u16, u16)>,
    // Distances from the end of frame_header() to our_ref and each
    // is_global decision, including inferred identities (§5.18.9.1).
    #[wire(skip)]
    pub(crate) global_motion_bits: [u16; 1 + super::references::REFS_PER_FRAME as usize],
    #[wire(skip)]
    pub(crate) switch_header: Option<SwitchHeader>,
    #[wire(skip)]
    pub(crate) switch_reference: Option<SwitchReference>,
    // Positions whose order hints were replaced by RESTRICTED_OH, including
    // restrictions left in the reference buffer by an earlier picture.
    #[wire(skip)]
    pub(crate) restricted_references: u8,
    // The §5.18.2 OLK import list, including its count, in the original
    // frame payload. The key's own long_term_id_plus_1 precedes this span.
    #[wire(skip)]
    pub(crate) open_import_bits: Option<(u16, u16)>,
    // Original payload coordinate, independent of any projected bit width.
    #[wire(skip)]
    pub(crate) order_hint_bit: Option<u16>,
    // A size inherited from an MFH has no frame bits. Keep the insertion
    // point after the original reference map, before prediction syntax.
    #[wire(skip)]
    pub(crate) mfh_size_bit: Option<u16>,
    // Distances to segmentation_enabled and the deblocking mask (after
    // any sub-PU flag), in the original, unexpanded header.
    #[wire(skip)]
    pub(crate) segmentation_from_end: Option<u16>,
    #[wire(skip)]
    pub(crate) deblocking_from_end: Option<u16>,
    // Maximum separation of the display hints used by inter prediction.
    #[wire(skip)]
    pub(crate) prediction_span: u32,
    // A reference in the final §7.7 list requires resampling. A SEF
    // inherits this fact only from the selected reconstruction.
    #[wire(skip)]
    pub(crate) scaled_prediction: bool,
    #[wire(skip)]
    display_hint: Option<i32>,
    #[wire(skip)]
    refresh: Option<u16>,
    #[wire(skip)]
    implicit_slots: Option<Vec<u8>>,
    #[wire(skip)]
    inherited_size: Option<(u32, u32)>,
    #[wire(skip)]
    inherited_q: Option<ReferenceQuantization>,
    #[wire(skip)]
    primary: Option<u8>,
    #[wire(skip)]
    missing_history: bool,
    /// Film-grain model selected for output.
    #[wire(syntax = "5.18.10.1", semantics = "6.17.10.1")]
    pub fgm_id: Option<u8>,
    /// Film-grain synthesis seed.
    #[wire(syntax = "5.18.10.1", semantics = "6.17.10.1")]
    pub grain_seed: Option<u16>,
}

impl Av2FrameInfo {
    pub(super) fn header_distance(before: usize, after: usize) -> Av2CodecResult<u16> {
        let bits = before
            .checked_sub(after)
            .ok_or(WireCodecError::LengthOverflow {
                value: after,
                max: before,
            })?;
        u16::try_from(bits).map_err(|_| {
            WireCodecError::LengthOverflow {
                value: bits,
                max: usize::from(u16::MAX),
            }
            .into()
        })
    }

    pub const fn output(&self) -> Av2Output {
        if self.frame_to_show_map_idx.is_some() {
            Av2Output::ShowExisting
        } else if self.immediate_output_frame {
            Av2Output::Immediate
        } else if self.implicit_output_frame {
            Av2Output::Implicit
        } else {
            Av2Output::NotOutput
        }
    }

    /// Effective prediction slot indices. Absent if a missing map prevents
    /// implicit ranking, empty for a picture with no reference dependencies.
    pub fn reference_slots(&self) -> Option<&[u8]> {
        if let Some(index) = self
            .frame_to_show_map_idx
            .as_ref()
            .or(self.bridge_frame_ref_idx.as_ref())
        {
            return Some(std::slice::from_ref(index));
        }
        self.parameters
            .as_ref()
            .and_then(|p| p.ref_frame_idx.as_deref())
            .or(self.implicit_slots.as_deref())
    }

    /// Slots updated on completion, after applying any inference rules.
    pub const fn refresh_mask(&self) -> Option<u16> {
        self.refresh
    }
    /// Extended display hint for the available syntax history.
    pub const fn display_order_hint(&self) -> Option<i32> {
        self.display_hint
    }
    /// Effective quantizer, including BRU, bridge and implicit TIP inheritance.
    pub fn base_q_idx(&self) -> Option<u16> {
        self.reference_quantization().map(|q| q.base_q_idx)
    }
    /// Frame U and V AC deltas before the sequence offset, including inheritance.
    pub fn delta_q_uv_ac(&self) -> Option<[i8; 2]> {
        self.reference_quantization().map(|q| q.delta_q_uv_ac)
    }
    pub(super) fn reference_quantization(&self) -> Option<ReferenceQuantization> {
        self.quantization
            .map(ReferenceQuantization::from)
            .or(self.inherited_q)
    }
    /// Position in the reference list, if a primary reference was selected.
    pub const fn primary_reference(&self) -> Option<u8> {
        self.primary
    }
    /// An unknown reference map prevented complete resolution on a mid-stream join.
    pub const fn missing_reference_history(&self) -> bool {
        self.missing_history
    }

    pub(super) fn slot<B: BitCursor>(b: &mut B, field: FieldSpec, slots: u8) -> Av2CodecResult<u8> {
        if slots == 1 {
            return Ok(0);
        }
        b.try_map_bits(field, (slots - 1).ilog2() + 1, |slot| {
            if slot >= u64::from(slots) {
                return Err(Av2CodecError::invalid("reference_slot", slot));
            }
            Ok(slot as u8)
        })
    }

    fn parse<B: BitCursor>(
        b: &mut B,
        ctx: Av2FrameContext<'_>,
        seq: &Av2SequenceHeader,
        mfh: Option<&Av2MultiFrameHeader>,
        initial: usize,
    ) -> Av2CodecResult<Self> {
        use Av2ObuType as Kind;
        let kind = ctx.header.obu_type;
        let f = Self::F;
        let prefix = b.scope(f.prefix, |b| {
            let prefix = Av2FrameHeaderPrefix::parse(b, kind)?;
            if !prefix.starts_frame() {
                return Err(b.field_error(
                    Av2FrameHeaderPrefix::F.is_first_tile_group,
                    Av2CodecError::invalid("is_first_tile_group", false),
                ));
            }
            if prefix.cur_mfh_id != Some(mfh.map_or(0, |h| h.mfh_id_minus_1 + 1))
                || mfh.is_some_and(|h| {
                    h.mfh_seq_header_id != seq.prefix.seq_header_id
                        || h.frame_size.is_some_and(|s| {
                            s.mfh_frame_width_minus_1 > seq.prefix.max_frame_width_minus_1
                                || s.mfh_frame_height_minus_1 > seq.prefix.max_frame_height_minus_1
                        })
                })
            {
                return Err(b.field_error(
                    Av2FrameHeaderPrefix::F.cur_mfh_id,
                    Av2CodecError::invalid("cur_mfh_id", prefix.cur_mfh_id.unwrap_or_default()),
                ));
            }
            if let Some(id) = prefix.seq_header_id_in_frame_header
                && id != seq.prefix.seq_header_id
            {
                return Err(b.field_error(
                    Av2FrameHeaderPrefix::F.seq_header_id_in_frame_header,
                    Av2CodecError::invalid("seq_header_id_in_frame_header", id),
                ));
            }
            Ok(prefix)
        })?;

        let single = seq.prefix.single_picture_header_flag;
        let key = matches!(kind, Kind::ClosedLoopKey | Kind::OpenLoopKey);
        let bridge = kind == Kind::BridgeFrame;
        let inter = &seq.sequence_inter_config;
        let long_bits = u32::from(inter.long_term_frame_id_bits);
        if (seq.prefix.still_picture && kind != Kind::ClosedLoopKey)
            || (kind == Kind::RasFrame && long_bits == 0)
            || (kind.is_tip_frame() && (!inter.enable_tip || inter.disable_tip_output))
        {
            return Err(Av2CodecError::invalid(
                "obu_type_for_sequence",
                kind.as_u8(),
            ));
        }
        let slots = seq.reference_slots();
        let mut info = Self {
            prefix,
            bridge_frame_ref_idx: None,
            frame_to_show_map_idx: None,
            sef_order_hint: None,
            restricted_prediction_switch: None,
            frame_is_inter: None,
            long_term_id_plus_1: None,
            ref_long_term_id: Vec::new(),
            immediate_output_frame: single || kind.is_sef(),
            implicit_output_frame: false,
            frame_size_override_flag: None,
            order_hint: None,
            parameters: None,
            prediction: None,
            intra: None,
            motion: None,
            tip_filter: None,
            disable_cdf_update: None,
            tile_info: None,
            quantization: None,
            tools: None,
            global_motion: None,
            display_hint: None,
            refresh: None,
            implicit_slots: None,
            inherited_size: None,
            inherited_q: None,
            primary: None,
            missing_history: false,
            tile_groups: Vec::new(),
            header_bits: None,
            coded_quantization_bits: None,
            tile_reuse_from_end: None,
            explicit_tip_q: None,
            tip_tile_bits: None,
            global_motion_bits: [0; 1 + super::references::REFS_PER_FRAME as usize],
            switch_header: None,
            switch_reference: None,
            restricted_references: 0,
            open_import_bits: None,
            order_hint_bit: None,
            mfh_size_bit: None,
            segmentation_from_end: None,
            deblocking_from_end: None,
            prediction_span: 0,
            scaled_prediction: false,
            fgm_id: None,
            grain_seed: None,
        };
        let view = |restricted| {
            ReferenceView::new(
                ctx.references,
                seq,
                ctx.header,
                ctx.first_picture_in_tu,
                restricted,
            )
        };
        if single {
            info.frame_size_override_flag = Some(false);
            info.display_hint = Some(0);
            info.refresh = view(false).refresh(&info)?;
            info.implicit_slots = Some(Vec::new());
            info.record_computed(b)?;
            let size = info.coded_size(seq, mfh).expect("single size");
            info.read_coded(b, kind, seq, mfh, size, None)?;
            return Ok(info);
        }
        if kind.is_sef() {
            let view = view(false);
            let slot = Self::slot(b, f.frame_to_show_map_idx, slots)?;
            info.frame_to_show_map_idx = Some(slot);
            let shown = view
                .reference(slot, &info)
                .map_err(|e| b.field_error(f.frame_to_show_map_idx, e))?;
            info.inherited_size = shown.map(|p| p.size);
            info.scaled_prediction = shown.is_some_and(|p| p.scaled_prediction);
            info.missing_history = shown.is_none();
            info.refresh = Some(0);
            let derive = b.try_map_bit(f.derive_sef_order_hint, |derive| {
                if derive && shown.is_some_and(|p| p.shown || p.showable) {
                    return Err(Av2CodecError::invalid("derive_sef_order_hint", derive));
                }
                Ok(derive)
            })?;
            if derive {
                info.display_hint = shown.map(|p| p.order_hint);
            } else {
                let width = u32::from(inter.order_hint_bits_minus_1.unwrap_or_default()) + 1;
                let low = b.u16_bits(f.sef_order_hint, width)?;
                info.sef_order_hint = Some(low);
                info.display_hint = Some(
                    view.order_hint(low, false)
                        .map_err(|e| b.field_error(f.sef_order_hint, e))?,
                );
            }
            info.record_computed(b)?;
            info.grain(b, seq)?;
            return Ok(info);
        }
        if bridge {
            info.bridge_frame_ref_idx = Some(Self::slot(b, f.bridge_frame_ref_idx, slots)?);
        } else if matches!(kind, Kind::Switch | Kind::RasFrame) {
            info.restricted_prediction_switch = Some(b.bit(f.restricted_prediction_switch)?);
        } else if key {
            info.long_term_id_plus_1 = Some(if long_bits == 0 {
                0
            } else {
                b.u8_bits(f.long_term_id_plus_1, long_bits)?
            });
        } else if !kind.is_tip_frame() {
            info.frame_is_inter = Some(b.bit(f.frame_is_inter)?);
        }
        let restricted = info.restricted_prediction_switch == Some(true);
        let view = view(restricted);
        if long_bits != 0 && matches!(kind, Kind::OpenLoopKey | Kind::RasFrame) {
            let start = b.available_bits_up_to(MAX_HEADER_BYTES * 8);
            let count = b.u8_bits(f.num_key_ref_frames, 3)?;
            for i in 0..count {
                info.ref_long_term_id
                    .push(b.scope_indexed(f.reference, u32::from(i), |b| {
                        b.try_map_bits(f.ref_long_term_id, long_bits, |value| {
                            if value == (1 << long_bits) - 1
                                || !view.may_have_long_term(value as u8)
                            {
                                return Err(Av2CodecError::invalid("ref_long_term_id", value));
                            }
                            Ok(value as u8)
                        })
                    })?);
            }
            if kind == Kind::OpenLoopKey {
                info.open_import_bits = Some((
                    Self::header_distance(initial, start)?,
                    Self::header_distance(start, b.available_bits_up_to(MAX_HEADER_BYTES * 8))?,
                ));
            }
        }
        if !bridge && kind != Kind::OpenLoopKey {
            info.immediate_output_frame = b.try_map_bit(f.immediate_output_frame, |immediate| {
                if seq.prefix.still_picture && !immediate {
                    return Err(Av2CodecError::invalid("immediate_output_frame", false));
                }
                Ok(immediate)
            })?;
        }
        if !bridge && !info.immediate_output_frame && !seq.prefix.monotonic_output_order_flag {
            info.implicit_output_frame = b.bit(f.implicit_output_frame)?;
        }
        if !bridge {
            info.frame_size_override_flag = Some(
                matches!(kind, Kind::Switch | Kind::RasFrame)
                    || b.bit(f.frame_size_override_flag)?,
            );
            let width = u32::from(inter.order_hint_bits_minus_1.unwrap_or_default()) + 1;
            info.order_hint_bit = Some(Self::header_distance(
                initial,
                b.available_bits_up_to(MAX_HEADER_BYTES * 8),
            )?);
            info.order_hint = Some(b.u16_bits(f.order_hint, width)?);
        }
        if let Some(low) = info.order_hint {
            info.display_hint = Some(
                view.order_hint(low, restricted)
                    .map_err(|e| b.field_error(f.order_hint, e))?,
            );
        }
        let source = info
            .bridge_frame_ref_idx
            .map(|index| {
                view.reference(index, &info)
                    .map_err(|e| b.field_error(f.bridge_frame_ref_idx, e))
            })
            .transpose()?
            .flatten();
        let intra = key || info.frame_is_inter == Some(false);
        let before_parameters = b.available_bits_up_to(MAX_HEADER_BYTES * 8);
        let size = b.scope(f.parameters, |b| {
            info.parameters = Some(Av2FrameParameters::parse(
                b, kind, seq, &info, &view, initial,
            )?);
            if info.frame_size_override_flag == Some(false)
                && mfh.is_some_and(|h| h.frame_size.is_some())
            {
                info.mfh_size_bit = Some(Self::header_distance(
                    initial,
                    b.available_bits_up_to(MAX_HEADER_BYTES * 8),
                )?);
            }
            info.refresh = view.refresh(&info).map_err(|e| {
                let p = info.parameters.as_ref().expect("parameters");
                let pf = Av2FrameParameters::F;
                if p.refresh_frame_flags.is_some() {
                    b.field_error(pf.refresh_frame_flags, e)
                } else if p.frame_to_refresh.is_some() {
                    b.field_error(pf.frame_to_refresh, e)
                } else {
                    e
                }
            })?;
            let params = info.parameters.as_ref().expect("parameters");
            if let Some(picture) = source {
                info.inherited_size = Some((
                    picture.size.0.min(
                        u32::from(params.bridge_frame_width_minus_1.expect("bridge width")) + 1,
                    ),
                    picture.size.1.min(
                        u32::from(params.bridge_frame_height_minus_1.expect("bridge height")) + 1,
                    ),
                ));
                info.display_hint = Some(picture.order_hint);
            }
            let size = info.coded_size(seq, mfh);
            if intra {
                info.implicit_slots = Some(Vec::new());
            } else if !bridge && params.ref_frame_idx.is_none() && size.is_some() {
                info.implicit_slots = view.implicit(info.display_hint.expect("coded hint"), size);
            }
            view.check_primary(&info)
                .map_err(|e| b.field_error(Av2FrameParameters::F.primary_ref_frame, e))?;
            Ok::<_, Av2CodecError>(size)
        })?;
        info.record_computed(b)?;
        let Some(size) = size else {
            info.missing_history = true;
            return Ok(info);
        };
        if intra {
            info.read_coded(b, kind, seq, mfh, size, None)?;
        } else if let Some(refs) = view.list(&info, size).map_err(|e| {
            if bridge {
                b.field_error(f.bridge_frame_ref_idx, e)
            } else {
                e
            }
        })? {
            for (i, picture) in refs.pictures.iter().enumerate() {
                if picture.order_hint == RESTRICTED_OH {
                    info.restricted_references |= 1 << i;
                }
            }
            if matches!(kind, Kind::Switch | Kind::RasFrame) {
                info.switch_header = Some(SwitchHeader {
                    prediction_bit: Self::header_distance(
                        initial,
                        b.available_bits_up_to(MAX_HEADER_BYTES * 8),
                    )?,
                    wiener: [None; 3],
                    ccso_from_end: [None; 3],
                    skip_from_end: 0,
                });
            } else if let Some(pos) = refs
                .pictures
                .iter()
                .position(|p| matches!(p.header.obu_type, Kind::Switch | Kind::RasFrame))
            {
                info.switch_reference = Some(SwitchReference {
                    primary_bit: Self::header_distance(initial, before_parameters)?,
                    motion_field_compatible: refs.pictures[pos].restricted_refs == 0
                        && pos + 1 == refs.pictures.len()
                        && refs.pictures[..pos].iter().all(|p| !p.inter),
                });
            }
            info.read_inter(b, kind, seq, mfh, size, &refs)?;
            info.scaled_prediction = refs.pictures.iter().any(|p| p.size != size);
            // §7.9 compares both each reference and its saved sources
            // against the current picture. Only follow these edges for
            // temporal motion fields. Independent references stop here.
            let temporal = info.prediction.is_some_and(|p| p.use_ref_frame_mvs);
            let (mut earliest, mut latest) = (refs.order_hint, refs.order_hint);
            for p in refs
                .pictures
                .iter()
                .filter(|p| p.order_hint != RESTRICTED_OH)
            {
                let [low, high] = if temporal {
                    p.reference_hint_range
                } else {
                    [p.order_hint; 2]
                };
                earliest = earliest.min(low);
                latest = latest.max(high);
            }
            info.prediction_span = latest.abs_diff(earliest);
        } else {
            info.missing_history = true;
        }
        Ok(info)
    }

    fn record_computed<B: BitCursor>(&self, b: &mut B) -> Av2CodecResult<()> {
        let f = Self::F;
        if let Some(hint) = self.display_hint {
            b.computed(f.resolved_order_hint, || {
                (SyntaxValue::Int(i64::from(hint)), None)
            });
        }
        if let Some(flags) = self.refresh {
            b.computed(f.resolved_refresh_flags, || {
                (SyntaxValue::UInt(flags.into()), None)
            });
        }
        if let Some(indices) = &self.implicit_slots {
            for (i, &index) in indices.iter().enumerate() {
                b.scope_indexed(f.derived_reference, i as u32, |b| {
                    b.computed(f.derived_ref_frame_idx, || {
                        (SyntaxValue::UInt(index.into()), None)
                    });
                    Ok::<_, Av2CodecError>(())
                })?;
            }
        }
        Ok(())
    }

    fn read_inter<B: BitCursor>(
        &mut self,
        b: &mut B,
        kind: Av2ObuType,
        seq: &Av2SequenceHeader,
        mfh: Option<&Av2MultiFrameHeader>,
        size: (u32, u32),
        refs: &FrameReferences,
    ) -> Av2CodecResult<()> {
        let f = Self::F;
        let prediction = b.scope(f.prediction, |b| {
            Av2Prediction::parse(b, seq, kind, refs, self.immediate_output_frame)
        })?;
        self.prediction = Some(prediction);
        let mut tile_reuse = None;
        let mut explicit_tip_q = None;
        let mut tip_tiles = None;
        if kind.is_tip_frame() {
            let pair = prediction
                .tip_reference_pair
                .expect("validated TIP output")
                .map(|i| refs.pictures[usize::from(i)].quantization);
            let q = ReferenceQuantization::tip_mean(pair);
            if seq.sequence_inter_config.enable_tip_explicit_qp {
                let before = b.available_bits_up_to(MAX_HEADER_BYTES * 8);
                self.quantization =
                    Some(b.scope(f.quantization, |b| Av2Quantization::parse(b, seq, true))?);
                explicit_tip_q = Some((
                    before,
                    b.available_bits_up_to(MAX_HEADER_BYTES * 8),
                    q.base_q_idx,
                ));
            } else {
                self.inherited_q = Some(q);
                b.computed(f.inherited_tip_base_q_idx, || {
                    (SyntaxValue::UInt(q.base_q_idx.into()), None)
                });
                if seq.prefix.chroma_format_idc != Av2ChromaFormat::Monochrome {
                    let [u, v] = q.delta_q_uv_ac;
                    b.computed(f.inherited_tip_delta_q_u_ac, || {
                        (SyntaxValue::Int(u.into()), None)
                    });
                    b.computed(f.inherited_tip_delta_q_v_ac, || {
                        (SyntaxValue::Int(v.into()), None)
                    });
                }
            }
            let filter = b.scope(f.tip_filter, |b| Av2TipFilter::parse(b, seq))?;
            self.tip_filter = Some(filter);
            if filter.apply_deblocking_filter_tip {
                let start = b.available_bits_up_to(MAX_HEADER_BYTES * 8);
                let (tiles, eligible) = b.scope(f.tile_info, |b| {
                    Av2TileInfo::parse(b, seq, size, kind, false)
                })?;
                tip_tiles = Some((start, b.available_bits_up_to(MAX_HEADER_BYTES * 8)));
                tile_reuse = eligible.then_some(start);
                self.tile_info = Some(tiles);
            }
        } else if prediction.bru_inactive || kind == Av2ObuType::BridgeFrame {
            if kind == Av2ObuType::BridgeFrame {
                self.tile_info = Some(b.scope(f.tile_info, |b| {
                    Av2TileInfo::parse(b, seq, size, kind, false).map(|(tiles, _)| tiles)
                })?);
            }
            self.inherited_q = Some(
                refs.pictures[usize::from(prediction.bru_ref.unwrap_or_default())].quantization,
            );
        } else {
            return self.read_coded(b, kind, seq, mfh, size, Some(refs));
        }
        if kind != Av2ObuType::BridgeFrame {
            self.record_primary(b, refs, self.base_q_idx().expect("TIP or BRU quantizer"));
        }
        self.grain(b, seq)?;
        let end = b.available_bits_up_to(MAX_HEADER_BYTES * 8);
        if let Some((before, after, inferred_base_q_idx)) = explicit_tip_q {
            self.explicit_tip_q = Some(ExplicitTipQuantization {
                start_from_end: Self::header_distance(before, end)?,
                width: Self::header_distance(before, after)?,
                inferred_base_q_idx,
                inferred_primary: refs.primary(None, inferred_base_q_idx),
            });
        }
        if let Some((before, after)) = tip_tiles {
            self.tip_tile_bits = Some((
                Self::header_distance(before, end)?,
                Self::header_distance(before, after)?,
            ));
        }
        if let Some(start) = tile_reuse {
            self.tile_reuse_from_end = Some(Self::header_distance(start, end)?);
        }
        Ok(())
    }

    fn record_primary<B: BitCursor>(&mut self, b: &mut B, refs: &FrameReferences, q: u16) {
        let signalled = self.parameters.as_ref().and_then(|p| p.primary_ref_frame);
        self.primary = refs.primary(signalled, q);
        if let Some(index) = self.primary {
            b.computed(Self::F.effective_primary_ref_frame, || {
                (SyntaxValue::UInt(index.into()), None)
            });
        }
    }

    fn grain<B: BitCursor>(&mut self, b: &mut B, seq: &Av2SequenceHeader) -> Av2CodecResult<()> {
        let f = Self::F;
        if seq.film_grain_params_present
            && (self.immediate_output_frame || self.implicit_output_frame)
            && (seq.prefix.single_picture_header_flag || b.bit(f.apply_grain)?)
        {
            self.fgm_id = Some(b.u8_bits(f.fgm_id, 3)?);
            self.grain_seed = Some(b.u16_bits(f.grain_seed, 16)?);
        }
        Ok(())
    }

    fn read_coded<B: BitCursor>(
        &mut self,
        b: &mut B,
        kind: Av2ObuType,
        seq: &Av2SequenceHeader,
        mfh: Option<&Av2MultiFrameHeader>,
        size: (u32, u32),
        refs: Option<&FrameReferences>,
    ) -> Av2CodecResult<()> {
        let f = Self::F;
        let intra = refs.is_none();
        let screen = b.scope(f.intra, |b| Av2IntraHeader::parse(b, seq, intra))?;
        self.intra = Some(screen);
        if !intra {
            self.motion = Some(b.scope(f.motion, |b| {
                Av2Motion::parse(b, seq, screen.force_integer_mv)
            })?);
        }
        self.disable_cdf_update = Some(b.bit(f.disable_cdf_update)?);
        let before_tiles = b.available_bits_up_to(MAX_HEADER_BYTES * 8);
        let (tiles, eligible) = b.scope(f.tile_info, |b| {
            Av2TileInfo::parse(b, seq, size, kind, intra)
        })?;
        let after_tiles = b.available_bits_up_to(MAX_HEADER_BYTES * 8);
        let q = b.scope(f.quantization, |b| Av2Quantization::parse(b, seq, false))?;
        let switch = matches!(kind, Av2ObuType::Switch | Av2ObuType::RasFrame);
        if let Some(refs) = refs
            && !switch
        {
            self.record_primary(b, refs, q.base_q_idx);
        }
        let ctx = FrameToolsInput {
            seq,
            mfh,
            size,
            tiles: &tiles,
            kind,
            intra,
            references: refs.map_or(&[], |r| r.pictures.as_slice()),
            has_primary: self.primary.is_some(),
            delta_warp: self
                .motion
                .is_some_and(|m| m.frame_enabled_motion_modes[DELTAWARP]),
        };
        let before_segments = b.available_bits_up_to(MAX_HEADER_BYTES * 8);
        let (mut deblocking, mut ccso, mut skip_mode) = (None, [None; 3], 0);
        let mut wiener = [(None, 0, 0, 0); 3];
        self.tools = Some(Box::new(b.scope(f.tools, |b| {
            Av2FrameTools::parse(b, &ctx, &q, |control, b| {
                let position = b.available_bits_up_to(MAX_HEADER_BYTES * 8);
                match control {
                    SwitchControl::Deblocking => deblocking = Some(position),
                    SwitchControl::WienerTemporal(p) => wiener[p].0 = Some(position),
                    SwitchControl::WienerStart(p, classes) => {
                        wiener[p].1 = position;
                        wiener[p].3 = classes;
                    }
                    SwitchControl::WienerEnd(p) => wiener[p].2 = position,
                    SwitchControl::Ccso(plane) => ccso[plane] = Some(position),
                    SwitchControl::SkipMode => skip_mode = position,
                }
            })
        })?));
        self.quantization = Some(q);
        self.tile_info = Some(tiles);
        let mut positions = [0; 1 + super::references::REFS_PER_FRAME as usize];
        if let Some(refs) = refs
            && seq.sequence_inter_config.enable_global_motion
            && b.bit(f.use_global_motion)?
        {
            positions[0] = b.available_bits_up_to(MAX_HEADER_BYTES * 8);
            self.global_motion = Some(b.scope(f.global_motion, |b| {
                Av2GlobalMotion::parse(b, &refs.pictures, refs.order_hint, switch, |i, b| {
                    positions[i + 1] = b.available_bits_up_to(MAX_HEADER_BYTES * 8);
                })
            })?);
        }
        self.grain(b, seq)?;
        let end = b.available_bits_up_to(MAX_HEADER_BYTES * 8);
        self.coded_quantization_bits = Some((
            Self::header_distance(after_tiles, end)?,
            Self::header_distance(after_tiles, before_segments)?,
        ));
        if eligible {
            self.tile_reuse_from_end = Some(Self::header_distance(before_tiles, end)?);
        }
        if self
            .tools
            .as_ref()
            .is_some_and(|t| t.segments.segmentation.is_some())
        {
            self.segmentation_from_end = Some(Self::header_distance(before_segments, end)?);
        }
        self.deblocking_from_end = deblocking
            .map(|pos| Self::header_distance(pos, end))
            .transpose()?;
        if let Some(header) = &mut self.switch_header {
            for (dst, (temporal, start, stop, reference_classes)) in
                header.wiener.iter_mut().zip(wiener)
            {
                if let Some(pos) = temporal {
                    *dst = Some(SwitchWiener {
                        temporal_from_end: Self::header_distance(pos, end)?,
                        start_from_end: Self::header_distance(start, end)?,
                        end_from_end: Self::header_distance(stop, end)?,
                        reference_classes,
                    });
                }
            }
            for (dst, src) in header.ccso_from_end.iter_mut().zip(ccso) {
                *dst = src.map(|pos| Self::header_distance(pos, end)).transpose()?;
            }
            header.skip_from_end = Self::header_distance(skip_mode, end)?;
        }
        if let Some(gm) = &self.global_motion {
            for (i, &position) in positions[..=gm.models.len()].iter().enumerate() {
                self.global_motion_bits[i] = Self::header_distance(position, end)?;
            }
        }
        Ok(())
    }

    // §§5.18.4.1 and 5.18.4.4. Only an explicit override decision allows
    // interpreting the selected MFH (or the sequence defaults) as picture size.
    pub(crate) fn coded_size(
        &self,
        sequence: &Av2SequenceHeader,
        mfh: Option<&Av2MultiFrameHeader>,
    ) -> Option<(u32, u32)> {
        if let Some(size) = self
            .inherited_size
            .or_else(|| self.parameters.as_ref().and_then(|p| p.inherited_size))
        {
            return Some(size);
        }
        let seq = &sequence.prefix;
        let max_w = seq.max_frame_width();
        let max_h = seq.max_frame_height();
        let (width, height) = match self.frame_size_override_flag {
            None => return None,
            Some(true) => {
                let (w, h) = self
                    .parameters
                    .as_ref()
                    .and_then(|p| p.frame_width_minus_1.zip(p.frame_height_minus_1))?;
                (u32::from(w) + 1, u32::from(h) + 1)
            }
            Some(false) => mfh.and_then(|h| h.frame_size).map_or((max_w, max_h), |s| {
                (
                    u32::from(s.mfh_frame_width_minus_1) + 1,
                    u32::from(s.mfh_frame_height_minus_1) + 1,
                )
            }),
        };
        Some((width, height))
    }

    pub(crate) fn retained_heap_bytes(&self) -> usize {
        self.ref_long_term_id.capacity()
            + self.implicit_slots.as_ref().map_or(0, Vec::capacity)
            + self.global_motion.as_ref().map_or(0, |p| {
                p.models.capacity() * size_of::<Option<Av2GlobalModel>>()
            })
            + self.tile_groups.capacity() * size_of::<Av2TileGroup>()
            + self
                .tile_groups
                .iter()
                .map(Av2TileGroup::retained_heap_bytes)
                .sum::<usize>()
            + self
                .tile_info
                .as_ref()
                .map_or(0, Av2TileInfo::retained_heap_bytes)
            + self
                .tools
                .as_ref()
                .map_or(0, |p| size_of::<Av2FrameTools>() + p.retained_heap_bytes())
            + self.parameters.as_ref().map_or(0, |p| {
                p.ref_frame_idx.as_ref().map_or(0, Vec::capacity) + p.found_ref.capacity()
            })
    }

    /// Number of frame_header() bits, excluding tile-group flags and alignment.
    pub const fn header_bits(&self) -> Option<u32> {
        self.header_bits
    }

    /// Offset of tile_size_bytes_minus_1 from the start of frame_header().
    pub fn tile_size_field_bit(&self) -> Option<u32> {
        self.tile_info.as_ref()?.tile_size_bytes_minus_1?;
        let (distance, _) = self.coded_quantization_bits?;
        self.header_bits?.checked_sub(u32::from(distance) + 2)
    }

    pub(super) fn uses_bru(&self) -> bool {
        self.prediction.is_some_and(|p| p.bru_ref.is_some())
    }
    pub(crate) fn inactive(&self) -> bool {
        self.prediction.is_some_and(|p| p.bru_inactive)
    }

    /// Full frame coverage is independent of decoding arithmetic-coded symbols.
    pub fn has_all_tiles(&self) -> bool {
        let Some(cfg) = &self.tile_info else {
            return false;
        };
        let mut next = 0;
        for group in &self.tile_groups {
            if group.tg_start != next
                || group.tg_end < next
                || group.tg_end >= cfg.grid().tile_count()
                || group.tiles.len() != usize::from(group.tg_end - next) + 1
            {
                return false;
            }
            next = group.tg_end + 1;
        }
        next == cfg.grid().tile_count()
    }
}

impl WireInspectWith<Av2FrameContext<'_>> for Av2FrameInfo {
    type Error = Av2CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        ctx: Av2FrameContext<'_>,
    ) -> Av2CodecResult<Self> {
        let Av2FrameContext {
            header,
            sequence,
            multi_frame,
            ..
        } = ctx;
        let kind = header.obu_type;
        if !kind.is_frame() {
            return Err(Av2CodecError::invalid("frame_obu_type", kind.as_u8()));
        }
        let seq = sequence.sequence_syntax().ok_or_else(|| {
            Av2CodecError::invalid("sequence_obu_type", sequence.header().obu_type.as_u8())
        })?;
        let mfh = multi_frame
            .map(|obu| {
                obu.multi_frame_header().ok_or_else(|| {
                    Av2CodecError::invalid("multi_frame_obu_type", obu.header().obu_type.as_u8())
                })
            })
            .transpose()?;
        let layers = super::ParameterLayers::new(header, sequence, multi_frame);
        if !layers.permitted(ctx.references.and_then(|r| r.layers))
            || header.mlayer_id() > seq.prefix.max_mlayer_id
            || header.tlayer_id() > seq.prefix.max_tlayer_id
            || (matches!(kind, Av2ObuType::Switch | Av2ObuType::RasFrame)
                && (0..header.mlayer_id()).any(|m| seq.layer_present(header.mlayer_id(), m)))
            || multi_frame.is_some_and(|m| !seq.allows_reference(header, m.header()))
        {
            return Err(Av2CodecError::invalid("frame_layer", header.mlayer_id()));
        }
        let scope = Self::F.frame_header_info;
        let total = c.remaining();
        let (mut info, partial) =
            c.msb_prefix::<MAX_HEADER_BYTES, _, _, Av2CodecError, _>(scope, |b| {
                let initial = b.available_bits_up_to(MAX_HEADER_BYTES * 8);
                let mut info = Self::parse(b, ctx, seq, mfh, initial)?;
                let consumed = initial - b.available_bits_up_to(MAX_HEADER_BYTES * 8);
                if info.missing_history && !kind.is_sef() {
                    // Only an unresolved middle-of-stream join can reach this
                    // branch. Never infer a grid, commit a slot or certify access.
                    let mut one = false;
                    let mut index = 0;
                    while !b.is_byte_aligned() {
                        one |= b.scope_indexed(Av2Obu::F.frame_fragment, index, |b| {
                            b.bit(Av2Obu::F.payload_remainder)
                        })?;
                        index += 1;
                    }
                    return Ok((info, Some(one)));
                }
                info.header_bits = Some((consumed - usize::from(kind.is_tile_group())) as u32);
                if kind.is_tile_group() && !info.inactive() {
                    let tiles = info.tile_info.as_ref().expect("coded tile layout");
                    let group = b.scope_indexed(Self::F.tile_groups, 0, |b| {
                        Av2TileGroup::parse_header(b, tiles, None, info.uses_bru())
                    })?;
                    info.tile_groups.push(group);
                } else {
                    Av2Obu::trailing_bits(b)?;
                }
                Ok((info, None))
            })?;
        if let Some(partial) = partial {
            if c.has_remaining() || !partial {
                Av2Obu::opaque_remainder(c, partial)?;
            }
        } else if let Some(group) = info.tile_groups.first_mut() {
            let tiles = info.tile_info.as_ref().expect("resolved tile layout");
            group.payload(c, total, tiles)?;
        } else if c.has_remaining() {
            let field = Av2Obu::F.trailing_zero_bit;
            let padding = c.bytes(field, c.remaining())?;
            if padding.iter().any(|&byte| byte != 0) {
                return Err(c.field_error(field, Av2CodecError::invalid("trailing_zero_bit", true)));
            }
        }
        Ok(info)
    }
}

#[test]
fn frame_header_coordinates_reject_reversed_or_overwide_distances() {
    let max = usize::from(u16::MAX);
    assert_eq!(Av2FrameInfo::header_distance(8, 8).unwrap(), 0);
    assert_eq!(Av2FrameInfo::header_distance(max + 1, 1).unwrap(), u16::MAX);
    assert!(Av2FrameInfo::header_distance(max + 1, 0).is_err());
    assert!(Av2FrameInfo::header_distance(7, 8).is_err());
}
