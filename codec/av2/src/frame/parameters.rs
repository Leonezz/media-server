//! Signalled frame refresh, reference mapping and frame dimensions (§§5.18.2, 5.18.4).

use super::{
    Av2FrameInfo,
    references::{REFS_PER_FRAME, RESTRICTED_OH, ReferenceView},
};
use crate::{
    errors::{Av2CodecError, Av2CodecResult},
    obu::Av2ObuType as Kind,
    seq::Av2SequenceHeader,
};
use wire_codec::{BitCursor, WireSchema};

wire_codec::value_table! {
    PrimaryReference, "av2.primary_ref_frame", media_standards::AV2, "6.17.2",
    [
        (Range(0, REFS_PER_FRAME as u64 - 1), Assigned, "Reference index", "Index into the current frame's reference list, below NumTotalRefs."),
        (Exact(REFS_PER_FRAME as u64), Assigned, "PRIMARY_REF_NONE", "No primary reference supplies the initial frame state."),
    ]
}

/// Frame-local references and size. A selected reference slot is not proof that
/// the slot contains a valid, decoded picture.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "frame_parameters", spec = media_standards::AV2, syntax = "5.18.2", semantics = "6.17.2")]
#[wire_transient(signal_primary_ref_frame, domain = Flag, doc = "Primary reference index follows.")]
#[wire_transient(has_refresh_frame_flags, domain = Flag, doc = "A short refresh index follows.")]
#[wire_transient(num_total_refs, domain = Numeric, doc = "Length of the explicit reference list.")]
#[wire_scope(reference, doc = "Explicit reference slot.")]
#[wire_scope(
    size_reference,
    syntax = "5.18.4.3",
    doc = "One reference considered for image size."
)]
pub struct Av2FrameParameters {
    /// Reference for the initial frame state. An explicit PRIMARY_REF_NONE differs from an omitted code.
    #[wire(values = PrimaryReference)]
    pub primary_ref_frame: Option<u8>,
    /// Disable probability initialization from a previous frame.
    #[wire(domain = Flag)]
    pub disable_cross_frame_cdf_init: Option<bool>,
    /// Signal a refresh mask instead of refreshing only the bridge source slot.
    #[wire(domain = Flag)]
    pub bridge_frame_overwrite_flag: Option<bool>,
    /// Single reference slot to refresh with short refresh syntax.
    #[wire(domain = Numeric)]
    pub frame_to_refresh: Option<u8>,
    /// Each set bit i replaces reference slot i with the decoded frame.
    #[wire(domain = Bitmask)]
    pub refresh_frame_flags: Option<u16>,
    /// Frame-level selection of explicit reference mapping.
    #[wire(domain = Flag)]
    pub frame_explicit_ref_frame_map: Option<bool>,
    /// Explicitly indexed references in coding order, including the empty list.
    #[wire(domain = Numeric)]
    pub ref_frame_idx: Option<Vec<u8>>,
    /// Use this reference's frame size when set. A clear bit continues the search.
    #[wire(syntax = "5.18.4.3", semantics = "6.17.4.3", domain = Flag)]
    pub found_ref: Vec<bool>,
    /// Signalled frame width minus one, in luma samples.
    #[wire(syntax = "5.18.4.1", semantics = "6.17.4.1", domain = Numeric)]
    pub frame_width_minus_1: Option<u16>,
    /// Signalled frame height minus one, in luma samples.
    #[wire(syntax = "5.18.4.1", semantics = "6.17.4.1", domain = Numeric)]
    pub frame_height_minus_1: Option<u16>,
    /// Bridge width upper bound. Actual dimensions require the reference picture.
    #[wire(syntax = "5.18.4.2", semantics = "6.17.4.2", domain = Numeric)]
    pub bridge_frame_width_minus_1: Option<u16>,
    /// Bridge height upper bound.
    #[wire(syntax = "5.18.4.2", semantics = "6.17.4.2", domain = Numeric)]
    pub bridge_frame_height_minus_1: Option<u16>,
    #[wire(skip)]
    pub(super) inherited_size: Option<(u32, u32)>,
    // Bit offset from the original OBU payload, including is_first_tile_group.
    // This also locates an inferred map flag in an implicit-only sequence.
    #[wire(skip)]
    pub(crate) reference_map_bit: Option<u16>,
}

impl Av2FrameParameters {
    pub(super) fn parse<B: BitCursor>(
        b: &mut B,
        kind: Kind,
        seq: &Av2SequenceHeader,
        info: &Av2FrameInfo,
        view: &ReferenceView<'_>,
        initial: usize,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let slots = seq.reference_slots();
        let key = matches!(kind, Kind::ClosedLoopKey | Kind::OpenLoopKey);
        let switch = matches!(kind, Kind::Switch | Kind::RasFrame);
        let bridge = kind == Kind::BridgeFrame;
        let intra = key || info.frame_is_inter == Some(false);
        let inter = &seq.sequence_inter_config;
        let mut result = Self {
            primary_ref_frame: None,
            disable_cross_frame_cdf_init: None,
            bridge_frame_overwrite_flag: None,
            frame_to_refresh: None,
            refresh_frame_flags: None,
            frame_explicit_ref_frame_map: None,
            ref_frame_idx: None,
            found_ref: Vec::new(),
            frame_width_minus_1: None,
            frame_height_minus_1: None,
            bridge_frame_width_minus_1: None,
            bridge_frame_height_minus_1: None,
            inherited_size: None,
            reference_map_bit: None,
        };
        if bridge {
            result.bridge_frame_overwrite_flag = Some(b.bit(f.bridge_frame_overwrite_flag)?);
        } else if !intra && !switch {
            let signal = b.bit(f.signal_primary_ref_frame)?;
            if !kind.is_tip_frame() {
                result.disable_cross_frame_cdf_init = Some(b.bit(f.disable_cross_frame_cdf_init)?);
            }
            if signal {
                result.primary_ref_frame = Some(b.u8_bits(f.primary_ref_frame, 3)?);
            }
        }
        let inferred_refresh = (matches!(kind, Kind::ClosedLoopKey | Kind::RasFrame)
            && seq.prefix.max_mlayer_id == 0)
            || result.bridge_frame_overwrite_flag == Some(false);
        if !inferred_refresh {
            if !switch && inter.enable_short_refresh_frame_flags {
                let refresh = key
                    || b.try_map_bit(f.has_refresh_frame_flags, |present| {
                        if !present && !info.immediate_output_frame {
                            return Err(Av2CodecError::invalid("has_refresh_frame_flags", false));
                        }
                        Ok(present)
                    })?;
                if refresh {
                    result.frame_to_refresh =
                        Some(Av2FrameInfo::slot(b, f.frame_to_refresh, slots)?);
                }
            } else {
                result.refresh_frame_flags =
                    Some(
                        b.try_map_bits(f.refresh_frame_flags, u32::from(slots), |flags| {
                            if (flags == 0 && !info.immediate_output_frame)
                                || (info.frame_is_inter == Some(false)
                                    && slots > 1
                                    && flags == (1 << slots) - 1)
                            {
                                return Err(Av2CodecError::invalid("refresh_frame_flags", flags));
                            }
                            Ok(flags as u16)
                        })?,
                    );
            }
        }

        let width_bits = u32::from(seq.prefix.frame_width_bits_minus_1) + 1;
        let height_bits = u32::from(seq.prefix.frame_height_bits_minus_1) + 1;
        if bridge {
            result.bridge_frame_width_minus_1 =
                Some(b.u16_bits(f.bridge_frame_width_minus_1, width_bits)?);
            result.bridge_frame_height_minus_1 =
                Some(b.u16_bits(f.bridge_frame_height_minus_1, height_bits)?);
            return Ok(result);
        }
        if !intra {
            if !switch {
                let remaining = b.available_bits_up_to(super::group::MAX_HEADER_BYTES * 8);
                result.reference_map_bit = Some(Av2FrameInfo::header_distance(initial, remaining)?);
            }
            if !switch && inter.explicit_ref_frame_map {
                result.frame_explicit_ref_frame_map = Some(b.bit(f.frame_explicit_ref_frame_map)?);
            }
            if switch || result.frame_explicit_ref_frame_map == Some(true) {
                let count = b.try_map_bits(f.num_total_refs, 3, |count| {
                    if count > u64::from(slots.min(REFS_PER_FRAME)) {
                        return Err(Av2CodecError::invalid("num_total_refs", count));
                    }
                    Ok(count as u8)
                })?;
                let mut refs = Vec::with_capacity(usize::from(count));
                for i in 0..count {
                    refs.push(b.scope_indexed(f.reference, u32::from(i), |b| {
                        let slot = Av2FrameInfo::slot(b, f.ref_frame_idx, slots)?;
                        view.reference(slot, info)
                            .map_err(|e| b.field_error(f.ref_frame_idx, e))?;
                        Ok::<_, Av2CodecError>(slot)
                    })?);
                }
                result.ref_frame_idx = Some(refs);
            }
        }

        if info.frame_size_override_flag == Some(true) {
            if !intra && !switch {
                let derived;
                let refs = if let Some(explicit) = &result.ref_frame_idx {
                    explicit
                } else {
                    // The pre-size list excludes restricted references. It
                    // need not have the same length as the final list.
                    let Some(indices) =
                        view.implicit(info.display_order_hint().expect("frame hint"), None)
                    else {
                        return Ok(result);
                    };
                    derived = indices;
                    &derived
                };
                for (i, &index) in refs.iter().enumerate() {
                    let found = b.scope_indexed(f.size_reference, i as u32, |b| {
                        b.try_map_bit(f.found_ref, |found| {
                            if found && let Some(p) = view.reference(index, info)? {
                                if p.order_hint == RESTRICTED_OH {
                                    return Err(Av2CodecError::invalid("found_ref", found));
                                }
                                result.inherited_size = Some(p.size);
                            }
                            Ok(found)
                        })
                    })?;
                    result.found_ref.push(found);
                    if found {
                        return Ok(result);
                    }
                }
            }
            result.frame_width_minus_1 =
                Some(b.try_map_bits(f.frame_width_minus_1, width_bits, |width| {
                    if width > u64::from(seq.prefix.max_frame_width_minus_1) {
                        return Err(Av2CodecError::invalid("frame_width_minus_1", width));
                    }
                    Ok(width as u16)
                })?);
            result.frame_height_minus_1 =
                Some(
                    b.try_map_bits(f.frame_height_minus_1, height_bits, |height| {
                        if height > u64::from(seq.prefix.max_frame_height_minus_1) {
                            return Err(Av2CodecError::invalid("frame_height_minus_1", height));
                        }
                        Ok(height as u16)
                    })?,
                );
        }
        Ok(result)
    }
}
