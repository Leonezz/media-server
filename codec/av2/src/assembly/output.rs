//! Syntax-only AV2 output ordering (§§5.18.2, 7.21.3–7.21.6 and 7.23).
//! Only a decoded frame instruction can trigger output here. A physical EOF
//! may be a cut recording, so it does not stand in for a decoder flush.

use super::{Av2FrameConfig, Av2Output, Av2TemporalUnit};
use crate::obu::Av2ObuType;

// §5.18.2 get_disp_order_hint excludes the upper half of this domain.
const DISPLAY_ORDER_HINT_BITS: u32 = 30;
const HINT_LIMIT: u64 = 1 << (DISPLAY_ORDER_HINT_BITS - 1);

/// Pictures released by a later instruction, around its own immediate output.
/// Each identity comes from an earlier call to [`Av2OutputOrder::observe`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Av2ImplicitOutputs<T> {
    pub before: Vec<T>,
    pub after: Vec<T>,
}

/// Tracks one complete single-layer coded sequence. No position is inferred
/// from the container clock or from the number of pictures in a record.
#[derive(Debug)]
pub struct Av2OutputOrder<T> {
    active: Option<Av2FrameConfig>,
    slots: Vec<Option<Reference<T>>>,
    last_output: Option<u64>,
}

#[derive(Debug, Clone, Copy)]
struct Reference<T> {
    hint: u64,
    // An already displayed picture still participates in hint expansion.
    pending: Option<T>,
}

impl<T> Default for Av2OutputOrder<T> {
    fn default() -> Self {
        Self {
            active: None,
            slots: Vec::new(),
            last_output: None,
        }
    }
}

impl<T> Av2OutputOrder<T> {
    /// A gap invalidates both the pending outputs and the order-hint epoch.
    pub fn reset(&mut self) {
        self.active = None;
        self.slots.clear();
        self.last_output = None;
    }
}

impl<T: Copy> Av2OutputOrder<T> {
    /// Supply one identity for an assembled TU with one coded picture. A
    /// missing result means no implicit display can be established. Explicit
    /// immediate output remains available from the original frame header.
    ///
    /// The supported interval starts with a closed-loop key and contains
    /// regular single-layer frames refreshing at most one slot. Other frame
    /// types, layer dependencies and ambiguous updates require a new key.
    pub fn observe(&mut self, unit: &Av2TemporalUnit, id: T) -> Option<Av2ImplicitOutputs<T>> {
        let result = self.advance(unit, id);
        if result.is_none() {
            self.reset();
        }
        result
    }

    fn advance(&mut self, unit: &Av2TemporalUnit, id: T) -> Option<Av2ImplicitOutputs<T>> {
        let [frame] = unit.frames() else { return None };
        let header = frame.header();
        let config = frame.config();
        let seq = config.syntax();
        if header.xlayer_id() != 0 || seq.prefix.max_mlayer_id != 0 || seq.prefix.max_tlayer_id != 0
        {
            return None;
        }
        let mut result = Av2ImplicitOutputs {
            before: Vec::new(),
            after: Vec::new(),
        };
        if header.obu_type == Av2ObuType::ClosedLoopKey {
            // startCVS flushes the preceding sequence before the current
            // sequence header takes effect. A still has no order hint.
            self.release_lower(HINT_LIMIT, &mut result.before);
            self.reset();
            if seq.prefix.single_picture_header_flag {
                return Some(result);
            }
        }
        let low = u64::from(frame.info().order_hint?);
        let (hint, refresh) = match header.obu_type {
            Av2ObuType::ClosedLoopKey => {
                self.slots.resize(usize::from(seq.reference_slots()), None);
                self.active = Some(config.clone());
                // The key writes every slot but only the first is valid (§7.23).
                (low, Some(0))
            }
            // Selecting another multi-frame header preserves the sequence (§7.3.8.7).
            Av2ObuType::RegularTileGroup if self.active.as_ref()?.same_sequence(config) => {
                let parameters = frame.info().parameters.as_ref()?;
                let slot = match (parameters.frame_to_refresh, parameters.refresh_frame_flags) {
                    (Some(index), None) => Some(usize::from(index)),
                    (None, Some(0) | None) => None,
                    (None, Some(mask)) if mask.is_power_of_two() => {
                        Some(mask.trailing_zeros() as usize)
                    }
                    _ => return None,
                };
                let bits = seq.sequence_inter_config.order_hint_bits_minus_1? + 1;
                let hint = self.expand(low, bits)?;
                (hint, slot)
            }
            _ => return None,
        };

        if let Some(index) = refresh {
            let previous = *self.slots.get(index)?;
            if let Some(Reference {
                hint,
                pending: Some(_),
            }) = previous
            {
                // Replacing an eligible slot triggers its output before the
                // current picture has entered the reference map.
                self.release_lower(hint, &mut result.before);
                self.release_from(hint, &mut result.before);
            }
        }
        // §7.3.6 requires strictly increasing output hints within this layer.
        // An overwrite may itself have advanced the last output. Conflicts
        // invalidate the entire deduction, including any releases above.
        if hint >= HINT_LIMIT
            || (!seq.prefix.monotonic_output_order_flag
                && frame.output() != Av2Output::NotOutput
                && (self.last_output.is_some_and(|last| hint <= last)
                    || self
                        .slots
                        .iter()
                        .flatten()
                        .any(|r| r.pending.is_some() && r.hint == hint)))
        {
            return None;
        }
        if let Some(index) = refresh {
            self.slots[index] = match frame.output() {
                Av2Output::Implicit => Some(Reference {
                    hint,
                    pending: Some(id),
                }),
                Av2Output::Immediate => Some(Reference {
                    hint,
                    pending: None,
                }),
                Av2Output::NotOutput => None,
                Av2Output::ShowExisting => return None,
            };
        }
        if frame.output() == Av2Output::Immediate {
            self.release_lower(hint, &mut result.before);
            self.last_output = Some(hint);
            self.release_from(hint.checked_add(1)?, &mut result.after);
        }
        Some(result)
    }

    // get_disp_order_hint uses the greatest *showable* valid reference,
    // not the last displayed picture. A half-range tie advances an epoch.
    fn expand(&self, low: u64, bits: u8) -> Option<u64> {
        let max = self
            .slots
            .iter()
            .flatten()
            .map(|r| r.hint)
            .max()
            .unwrap_or(0);
        let period = 1u64 << bits;
        match max.checked_sub(period / 2 + low) {
            Some(delta) => low.checked_add((delta / period + 1).checked_mul(period)?),
            None => Some(low),
        }
    }

    fn release_lower(&mut self, limit: u64, output: &mut Vec<T>) {
        while let Some(reference) = self
            .slots
            .iter_mut()
            .flatten()
            .filter(|r| r.pending.is_some() && r.hint < limit)
            .min_by_key(|r| r.hint)
        {
            output.extend(reference.pending.take());
        }
    }

    fn release_from(&mut self, mut hint: u64, output: &mut Vec<T>) {
        // Stop at the first hole. At most NumRefFrames slots can be released.
        for _ in 0..self.slots.len() {
            let start = output.len();
            for reference in self.slots.iter_mut().flatten().filter(|r| r.hint == hint) {
                output.extend(reference.pending.take());
            }
            if output.len() == start {
                break;
            }
            self.last_output = Some(hint);
            hint += 1;
        }
    }
}
