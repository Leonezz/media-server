//! Contextual frame-header fields through references, size and intra tools (§5.18.2).
//! The input to this inspection is the payload of one frame-bearing OBU.

use wire_codec::{BitCursor, ByteCursor, FieldSpec, StructSchema, WireInspectWith, WireSchema};

use super::{
    Av2FrameHeaderPrefix, Av2FrameParameters, Av2IntraHeader, Av2KeyFrameTail, Av2MultiFrameHeader,
};
use crate::{
    errors::{Av2CodecError, Av2CodecResult},
    obu::{Av2Obu, Av2ObuType},
    seq::Av2SequenceHeader,
};

/// Immutable source records for a single frame-header inspection. The sequence
/// is the one selected directly or through the referenced multi-frame header.
#[derive(Debug, Clone, Copy)]
pub struct Av2FrameContext<'a> {
    pub kind: Av2ObuType,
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

/// Frame syntax resolved against an immutable sequence. For coded pictures the
/// remaining header and entropy-coded tile data are explicitly left opaque.
/// SEF has no tiles and its complete header and trailing bits are checked.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_frame_info", spec = media_standards::AV2, syntax = "5.18.2", semantics = "6.17.2")]
#[wire_scope(
    frame_header_info,
    doc = "Context-dependent portion of the frame-bearing OBU."
)]
#[wire_scope(reference, doc = "One required long-term reference.")]
#[wire_transient(num_key_ref_frames, domain = Numeric, doc = "Number of long-term reference identifiers.")]
#[wire_transient(derive_sef_order_hint, domain = Flag, doc = "True when sef_order_hint is absent.")]
#[wire_transient(
    apply_grain,
    domain = Flag,
    syntax = "5.18.10.1",
    doc = "Presence of a film-grain reference on SEF."
)]
pub struct Av2FrameInfo {
    /// Group boundary and configuration references, including any repeated header.
    #[wire(domain = Structure)]
    pub prefix: Av2FrameHeaderPrefix,
    /// Bridge reference slot.
    #[wire(domain = Numeric)]
    pub bridge_frame_ref_idx: Option<u8>,
    /// Slot selected by a show-existing-frame instruction.
    #[wire(domain = Numeric)]
    pub frame_to_show_map_idx: Option<u8>,
    /// Explicit SEF order hint. Absent when inherited from the reference slot.
    #[wire(domain = Numeric)]
    pub sef_order_hint: Option<u16>,
    /// Restrict the available reference frames for a switch or RAS frame.
    #[wire(domain = Flag)]
    pub restricted_prediction_switch: Option<bool>,
    /// True for inter coding, false for intra-only coding in a regular or leading tile group.
    #[wire(domain = Flag)]
    pub frame_is_inter: Option<bool>,
    /// Long-term key frame ID plus one. Zero means no assigned ID.
    #[wire(domain = Identifier)]
    pub long_term_id_plus_1: Option<u8>,
    /// Referenced long-term frames, in signalled order.
    #[wire(domain = Identifier)]
    pub ref_long_term_id: Vec<u8>,
    /// Queue this frame for output immediately after decoding when set.
    #[wire(domain = Flag)]
    pub immediate_output_frame: bool,
    /// Queue this frame through output_frame_buffers when set. Display may be deferred.
    #[wire(domain = Flag)]
    pub implicit_output_frame: bool,
    /// Whether this picture overrides sequence or multi-frame dimensions.
    /// Absent on SEF and bridge instructions.
    #[wire(domain = Flag)]
    pub frame_size_override_flag: Option<bool>,
    /// Low-order bits of the signalled display hint, not a timestamp.
    #[wire(domain = Numeric)]
    pub order_hint: Option<u16>,
    /// Refresh, explicit reference slots and picture dimensions for a coded frame.
    #[wire(domain = Structure)]
    pub parameters: Option<Av2FrameParameters>,
    /// Intra-only and key frame tools, including any resolved tile/quantizer fields.
    #[wire(domain = Structure)]
    pub intra: Option<Av2IntraHeader>,
    /// Additional parameters resolved for a single-tile CLK.
    #[wire(domain = Structure)]
    pub key_frame_tail: Option<Av2KeyFrameTail>,
    /// Exact byte range of the aligned, entropy-coded tile in the OBU payload.
    /// Locating this range does not decode the tile or verify its symbols.
    #[wire(syntax = "5.20.1", semantics = "6.19.1", domain = Opaque)]
    pub tile_group_payload: Option<std::ops::Range<usize>>,
    /// Film-grain model selected by an SEF instruction.
    #[wire(syntax = "5.18.10.1", semantics = "6.17.10.1", domain = Identifier)]
    pub fgm_id: Option<u8>,
    /// Film-grain synthesis seed for SEF.
    #[wire(syntax = "5.18.10.1", semantics = "6.17.10.1", domain = Numeric)]
    pub grain_seed: Option<u16>,
}

impl Av2FrameInfo {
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
        kind: Av2ObuType,
        seq: &Av2SequenceHeader,
        mfh: Option<&Av2MultiFrameHeader>,
    ) -> Av2CodecResult<Self> {
        use Av2ObuType as Kind;
        let f = Self::F;
        let prefix = b.scope(f.prefix, |b| {
            let prefix = Av2FrameHeaderPrefix::parse(b, kind)?;
            match prefix.frame_header_present_flag {
                Some(false) => Err(b.field_error(
                    Av2FrameHeaderPrefix::F.frame_header_present_flag,
                    Av2CodecError::invalid("frame_header_present_flag", false),
                )),
                Some(true) => Av2FrameHeaderPrefix::references(b, kind, Some(false)),
                None => Ok(prefix),
            }
        })?;
        if prefix.cur_mfh_id != Some(mfh.map_or(0, |h| h.mfh_id_minus_1 + 1))
            || mfh.is_some_and(|h| h.mfh_seq_header_id != seq.prefix.seq_header_id)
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
            intra: None,
            key_frame_tail: None,
            tile_group_payload: None,
            fgm_id: None,
            grain_seed: None,
        };
        if single {
            info.frame_size_override_flag = Some(false);
            info.read_intra(b, kind, seq, mfh)?;
            return Ok(info);
        }
        if kind.is_sef() {
            info.frame_to_show_map_idx = Some(Self::slot(b, f.frame_to_show_map_idx, slots)?);
            if !b.bit(f.derive_sef_order_hint)? {
                let width = u32::from(inter.order_hint_bits_minus_1.unwrap_or_default()) + 1;
                info.sef_order_hint = Some(b.u16_bits(f.sef_order_hint, width)?);
            }
            if seq.film_grain_params_present && b.bit(f.apply_grain)? {
                info.fgm_id = Some(b.u8_bits(f.fgm_id, 3)?);
                info.grain_seed = Some(b.u16_bits(f.grain_seed, 16)?);
            }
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
        if long_bits != 0 && matches!(kind, Kind::OpenLoopKey | Kind::RasFrame) {
            let count = b.u8_bits(f.num_key_ref_frames, 3)?;
            for i in 0..count {
                info.ref_long_term_id
                    .push(b.scope_indexed(f.reference, u32::from(i), |b| {
                        b.try_map_bits(f.ref_long_term_id, long_bits, |value| {
                            if value == (1 << long_bits) - 1 {
                                return Err(Av2CodecError::invalid("ref_long_term_id", value));
                            }
                            Ok(value as u8)
                        })
                    })?);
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
            info.order_hint = Some(b.u16_bits(f.order_hint, width)?);
        }
        info.parameters = Some(b.scope(f.parameters, |b| {
            Av2FrameParameters::parse(b, kind, seq, &info, slots)
        })?);
        if key || info.frame_is_inter == Some(false) {
            info.read_intra(b, kind, seq, mfh)?;
        }
        Ok(info)
    }

    fn read_intra<B: BitCursor>(
        &mut self,
        b: &mut B,
        kind: Av2ObuType,
        seq: &Av2SequenceHeader,
        mfh: Option<&Av2MultiFrameHeader>,
    ) -> Av2CodecResult<()> {
        let grid = self
            .coded_size(seq, mfh)
            .and_then(|(w, h)| seq.inherited_tile_grid(w, h, true));
        let intra = b.scope(Self::F.intra, |b| Av2IntraHeader::parse(b, seq, grid))?;
        self.intra = Some(intra);
        let modes = &seq.sequence_transform_quant_entropy_config;
        if kind == Av2ObuType::ClosedLoopKey
            && grid.is_some_and(|g| g.tile_count() == 1)
            && !seq.film_grain_params_present
            && !modes.y_dc_delta_q_enabled
            && !modes.uv_dc_delta_q_enabled
            && !modes.uv_ac_delta_q_enabled
            && let Some(base) = intra.base_q_idx
        {
            self.key_frame_tail = Some(b.scope(Self::F.key_frame_tail, |b| {
                Av2KeyFrameTail::parse(b, seq, mfh, base)
            })?);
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
            + self.parameters.as_ref().map_or(0, |p| {
                p.ref_frame_idx.as_ref().map_or(0, Vec::capacity) + p.found_ref.capacity()
            })
    }

    pub(crate) fn matches_copy(&self, mut copy: Self) -> bool {
        // The group flags precede frame_header_copy() and are not part of it.
        copy.prefix.is_first_tile_group = self.prefix.is_first_tile_group;
        copy.prefix.frame_header_present_flag = self.prefix.frame_header_present_flag;
        *self == copy
    }
}

impl WireInspectWith<Av2FrameContext<'_>> for Av2FrameInfo {
    type Error = Av2CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        Av2FrameContext {
            kind,
            sequence,
            multi_frame,
        }: Av2FrameContext<'_>,
    ) -> Av2CodecResult<Self> {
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
        let scope = Self::F.frame_header_info;
        if kind.is_sef() {
            c.msb_bits(scope, c.remaining(), |b| {
                let info = Self::parse(b, kind, seq, mfh)?;
                Av2Obu::trailing_bits(b)?;
                Ok(info)
            })
        } else {
            let total = c.remaining();
            let (mut info, partial_one) =
                Av2Obu::read_prefix(c, scope, |b| Self::parse(b, kind, seq, mfh))?;
            if info
                .key_frame_tail
                .is_some_and(|tail| tail.reduced_tx_set.is_some())
            {
                let start = total - c.remaining();
                let field = Self::F.tile_group_payload;
                let bytes = c.bytes(field, c.remaining().max(1))?;
                // §8.2.4 consumes the stop bit inside the last tile. A stop
                // bit with only padding cannot supply even one coded bit.
                if !bytes
                    .iter()
                    .rposition(|&byte| byte != 0)
                    .is_some_and(|i| i > 0 || bytes[i] != 0x80)
                {
                    return Err(c.field_error(
                        field,
                        Av2CodecError::invalid("tile_group_payload", bytes.len() as u64),
                    ));
                }
                info.tile_group_payload = Some(start..total);
            } else if c.has_remaining() {
                Av2Obu::opaque_remainder(c, partial_one)?;
            }
            Ok(info)
        }
    }
}
