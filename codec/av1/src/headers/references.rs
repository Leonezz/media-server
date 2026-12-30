//! Reference-slot selection, modular order hints, and frame geometry.

use wire_codec::{BitCursor, FieldSpec, SyntaxValue, WireSchema};

use super::{FrameHeader, HeaderContext, frame_id_expired, invalid, relative_dist};
use crate::{
    errors::{Av1CodecError, Av1CodecResult},
    seq::Av1SequenceHeader,
};

#[derive(WireSchema)]
#[wire(name = "frame_references", spec = media_standards::AV1, syntax = "5.9.2")]
#[wire_transient(
    frame_refs_short_signaling,
    domain = Flag,
    doc = "Uses the LAST and GOLDEN slot indices and order hints to derive the remaining reference slots."
)]
#[wire_transient(
    last_frame_idx,
    domain = Numeric,
    doc = "Reference slot selected as LAST in short signaling. Its order hint must precede that of the current frame."
)]
#[wire_transient(
    gold_frame_idx,
    domain = Numeric,
    doc = "Reference slot selected as GOLDEN in short signaling. Its order hint must precede that of the current frame."
)]
#[wire_scope(
    reference,
    doc = "Logical reference slot entry indexed 0..=6 (LAST through ALTREF), carrying slot selection, order hint, and optional frame ID delta."
)]
#[wire_transient(
    ref_frame_idx,
    domain = Numeric,
    doc = "Explicit 3-bit physical reference slot index (0..=7) for this logical reference when short signaling is not used."
)]
#[wire_computed(
    derived_ref_frame_idx,
    domain = Numeric,
    rename = "ref_frame_idx",
    id = "derived_ref_frame_idx",
    semantics = "7.8",
    doc = "Slot selected by short signaling from LAST, GOLDEN and relative order hints."
)]
#[wire_transient(
    delta_frame_id_minus_1,
    domain = Numeric,
    doc = "Raw unsigned frame ID offset biased by -1 validating the selected reference slot's frame ID when frame IDs are enabled."
)]
#[wire_computed(
    order_hint,
    domain = Numeric,
    doc = "Order hint read from the stored header of the selected reference slot."
)]
#[wire_scope(
    size_reference,
    doc = "Candidate reference slot probe indexed 0..=6 while searching for a reference frame whose dimensions to inherit."
)]
#[wire_transient(
    found_ref,
    domain = Flag,
    doc = "Stops the size reference search and inherits upscaled and render dimensions from the enclosing reference slot."
)]
#[wire_transient(
    frame_width_minus_1,
    domain = Numeric,
    doc = "Frame width in pixels minus one, before super-resolution downscaling. The decoded width cannot exceed the sequence maximum."
)]
#[wire_transient(
    frame_height_minus_1,
    domain = Numeric,
    doc = "Frame height in pixels minus one. The decoded height cannot exceed the sequence maximum."
)]
#[wire_transient(
    use_superres,
    domain = Flag,
    doc = "Enables horizontal super-resolution downscaling of coded width when allowed by the sequence and gates coded_denom."
)]
#[wire_transient(
    coded_denom,
    domain = Numeric,
    doc = "Add 9 to this three-bit code to obtain the super-resolution denominator used to compute the coded width."
)]
#[wire_transient(
    render_and_frame_size_different,
    domain = Flag,
    doc = "Signals explicit render dimensions. A clear bit uses the upscaled frame dimensions."
)]
#[wire_transient(
    render_width_minus_1,
    domain = Numeric,
    doc = "Raw 16-bit render width biased by -1 in pixels when render_and_frame_size_different is set."
)]
#[wire_transient(
    render_height_minus_1,
    domain = Numeric,
    doc = "Raw 16-bit render height biased by -1 in pixels when render_and_frame_size_different is set."
)]
#[wire_computed(
    frame_width,
    domain = Numeric,
    unit = "px",
    syntax = "5.9.8",
    doc = "Coded width, rounded from upscaled width times eight divided by the super-resolution denominator."
)]
#[wire_computed(
    frame_height,
    domain = Numeric,
    unit = "px",
    syntax = "5.9.5",
    syntax = "5.9.7",
    doc = "Height from a reference frame, the explicit frame size or the sequence maximum."
)]
#[wire_computed(
    upscaled_width,
    domain = Numeric,
    unit = "px",
    syntax = "5.9.5",
    syntax = "5.9.7",
    doc = "Width before coded-width scaling, from a reference frame, an explicit size or the sequence maximum."
)]
struct Refs;

impl<'a> HeaderContext<'a> {
    pub(super) fn reference(&self, slot: u8) -> Av1CodecResult<&'a FrameHeader> {
        self.references[slot as usize].ok_or(Av1CodecError::MissingReference { slot })
    }

    /// §5.9.4 and §5.9.2. Keep these changes local to the pending frame.
    pub(super) fn invalidate(
        &mut self,
        show_key: bool,
        current_id: Option<u16>,
        hints: Option<[u8; 8]>,
    ) -> u8 {
        let mut mask = 0;
        for (index, slot) in self.references.iter_mut().enumerate() {
            let expired = slot.is_some_and(|reference| {
                hints.is_some_and(|h| h[index] != reference.order_hint)
                    || frame_id_expired(self.sequence, current_id, reference.current_frame_id)
            });
            if show_key || expired {
                *slot = None;
                mask |= 1 << index;
            }
        }
        mask
    }
}

/// §7.8. The latest candidate wins ties by *highest* slot index, the
/// earliest by lowest. A slot is used once until the final fallback.
fn short_refs(last: u8, gold: u8, distances: [i32; 8]) -> [u8; 7] {
    let mut refs = [None; 7];
    refs[0] = Some(last);
    refs[3] = Some(gold);
    let mut used = (1u8 << last) | (1 << gold);
    for (logical, backwards) in [6, 4, 5]
        .map(|i| (i, true))
        .into_iter()
        .chain([1, 2, 4, 5, 6].map(|i| (i, false)))
    {
        if refs[logical].is_some() {
            continue;
        }
        // ALTREF first takes the farthest future frame. BWDREF and
        // ALTREF2 then take closest future frames, before filling gaps.
        let candidates =
            (0..8).filter(|&i| used & (1 << i) == 0 && (distances[i] >= 0) == backwards);
        let selected = if backwards && logical != 6 {
            candidates.min_by_key(|&i| distances[i])
        } else {
            candidates.max_by_key(|&i| distances[i])
        };
        if let Some(slot) = selected {
            refs[logical] = Some(slot as u8);
            used |= 1 << slot;
        }
    }
    let oldest = (0..8).min_by_key(|&i| distances[i]).unwrap_or(0);
    refs.map(|slot| slot.unwrap_or(oldest as u8))
}

pub(super) struct ReferenceMap {
    pub slots: [u8; 7],
    pub hints: [u8; 7],
}

impl ReferenceMap {
    pub(super) fn read<C: BitCursor>(
        b: &mut C,
        ctx: &HeaderContext<'_>,
        current_id: Option<u16>,
        order_hint: u8,
    ) -> Av1CodecResult<Self> {
        let f = &Refs::F;
        let tools = &ctx.sequence.tools;
        let bits = tools.order_hint_bits;
        let short = bits != 0 && b.bit(f.frame_refs_short_signaling)?;
        let mut slots = if short {
            let distances = ctx
                .references
                .map(|entry| relative_dist(entry.map_or(0, |h| h.order_hint), order_hint, bits));
            let mut index = |field, name| {
                b.try_map_bits(field, 3, |v| {
                    ctx.reference(v as u8)?;
                    (distances[v as usize] < 0)
                        .then_some(v as u8)
                        .ok_or_else(|| invalid(name, "must precede the current frame"))
                })
            };
            let last = index(f.last_frame_idx, "last_frame_idx")?;
            let gold = index(f.gold_frame_idx, "gold_frame_idx")?;
            short_refs(last, gold, distances)
        } else {
            [0; 7]
        };
        let mut hints = [0; 7];
        for (i, slot) in slots.iter_mut().enumerate() {
            b.scope_indexed(f.reference, i as u32, |b| -> Av1CodecResult<()> {
                if short {
                    b.computed(f.derived_ref_frame_idx, || {
                        (SyntaxValue::UInt((*slot).into()), None)
                    });
                } else {
                    *slot = b.try_map_bits(f.ref_frame_idx, 3, |v| {
                        ctx.reference(v as u8).map(|_| v as u8)
                    })?;
                }
                let reference = ctx.reference(*slot)?;
                hints[i] = reference.order_hint;
                b.computed(f.order_hint, || (SyntaxValue::UInt(hints[i].into()), None));
                if let (Some(id), Some(len)) = (current_id, tools.frame_id_lengths) {
                    let modulo = 1u32 << (len.delta + len.additional);
                    b.try_map_bits(f.delta_frame_id_minus_1, len.delta.into(), |v| {
                        let expected = (u32::from(id) + modulo - 1 - v as u32) % modulo;
                        (reference.current_frame_id == Some(expected as u16))
                            .then_some(v)
                            .ok_or_else(|| {
                                invalid("delta_frame_id_minus_1", "reference frame ID mismatch")
                            })
                    })?;
                }
                Ok(())
            })?;
        }
        Ok(Self { slots, hints })
    }

    pub(super) fn skip_pair(&self, order_hint: u8, bits: u8) -> Option<[u8; 2]> {
        let nearest = |base, past| {
            let mut best = None;
            for (index, &hint) in self.hints.iter().enumerate() {
                let distance = relative_dist(hint, base, bits);
                if (past && distance < 0 || !past && distance > 0)
                    && best.is_none_or(|prev: usize| {
                        let d = relative_dist(hint, self.hints[prev], bits);
                        if past { d > 0 } else { d < 0 }
                    })
                {
                    best = Some(index);
                }
            }
            best
        };
        let forward = nearest(order_hint, true)?;
        let other = nearest(order_hint, false).or_else(|| nearest(self.hints[forward], true))?;
        Some([forward.min(other) as u8 + 1, forward.max(other) as u8 + 1])
    }
}

pub(super) struct Size {
    pub width: usize,
    pub height: usize,
    pub upscaled_width: usize,
    pub render_width: usize,
    pub render_height: usize,
    pub superres_denom: u8,
}

fn dimension<C: BitCursor>(
    b: &mut C,
    field: FieldSpec,
    bits: u8,
    max: usize,
) -> Av1CodecResult<usize> {
    let raw = b.try_map_bits(field, bits.into(), |v| {
        (v < max as u64)
            .then_some(v)
            .ok_or_else(|| invalid(field.descriptor().name, "exceeds the sequence maximum"))
    })?;
    Ok(raw as usize + 1)
}

impl Size {
    pub(super) fn read<C: BitCursor>(
        b: &mut C,
        ctx: &HeaderContext<'_>,
        references: Option<&ReferenceMap>,
        override_size: bool,
        resilient: bool,
    ) -> Av1CodecResult<Self> {
        let f = &Refs::F;
        let mut found = None;
        if let Some(refs) = references
            && override_size
            && !resilient
        {
            for (index, &slot) in refs.slots.iter().enumerate() {
                if b.scope_indexed(f.size_reference, index as u32, |b| b.bit(f.found_ref))? {
                    found = Some(ctx.reference(slot)?);
                    break;
                }
            }
        }
        let seq: &Av1SequenceHeader = ctx.sequence;
        let [wb, hb] = seq.dimension_bits()?;
        let mw = seq.max_frame_width.get() as usize;
        let mh = seq.max_frame_height.get() as usize;
        let (upscaled_width, height) = if let Some(source) = found {
            if !(1..=mw).contains(&source.upscaled_width) || !(1..=mh).contains(&source.height) {
                return Err(invalid(
                    "found_ref",
                    "reference dimensions outside the sequence",
                ));
            }
            (source.upscaled_width, source.height)
        } else if override_size {
            (
                dimension(b, f.frame_width_minus_1, wb, mw)?,
                dimension(b, f.frame_height_minus_1, hb, mh)?,
            )
        } else {
            (mw, mh)
        };
        let superres_denom = if seq.tools.enable_superres && b.bit(f.use_superres)? {
            9 + b.u8_bits(f.coded_denom, 3)?
        } else {
            8
        };
        let denom = usize::from(superres_denom);
        let width = (upscaled_width * 8 + denom / 2) / denom;
        let (render_width, render_height) = if let Some(source) = found {
            (source.render_width, source.render_height)
        } else if b.bit(f.render_and_frame_size_different)? {
            (
                b.u16_bits(f.render_width_minus_1, 16)? as usize + 1,
                b.u16_bits(f.render_height_minus_1, 16)? as usize + 1,
            )
        } else {
            (upscaled_width, height)
        };
        if let Some(refs) = references {
            for &slot in &refs.slots {
                let r = ctx.reference(slot)?;
                if 2 * width < r.upscaled_width
                    || 2 * height < r.height
                    || width > 16 * r.upscaled_width
                    || height > 16 * r.height
                {
                    return Err(invalid(
                        "frame_size",
                        "reference exceeds the allowed scaling ratio",
                    ));
                }
            }
        }
        b.computed(f.upscaled_width, || {
            (SyntaxValue::UInt(upscaled_width as u64), None)
        });
        b.computed(f.frame_width, || (SyntaxValue::UInt(width as u64), None));
        b.computed(f.frame_height, || (SyntaxValue::UInt(height as u64), None));
        Ok(Self {
            width,
            height,
            upscaled_width,
            render_width,
            render_height,
            superres_denom,
        })
    }
}
