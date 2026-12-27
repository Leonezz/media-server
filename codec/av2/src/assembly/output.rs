//! AV2 §§5.18.2, 7.21 and 7.23. Only a committed instruction releases a
//! picture here. A cut recording does not imply a decoder end-of-sequence flush.

use super::{Av2AssemblyPosition, Av2CodedFrame, Av2Output, Av2TemporalUnit};
use crate::{
    frame::{Av2ReferenceState, leading},
    obu::Av2ObuType as Kind,
};

/// Implicit pictures released around one frame instruction. The current
/// immediate output or show-existing display is supplied by the instruction
/// itself. Even a hidden reconstruction can release an older picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Av2ImplicitOutputs<T> {
    pub before: Vec<T>,
    pub after: Vec<T>,
}

/// Tracks a single-layer sequence across committed temporal units. Only the
/// order hints resolved by the frame parser participate in the output order.
#[derive(Debug)]
pub struct Av2OutputOrder<T> {
    position: Option<Av2AssemblyPosition>,
    references: Av2ReferenceState,
    // Sorted by display order. Each implicit picture appears once even if it
    // occupies several slots, so this list is bounded by NumRefFrames.
    pending: Vec<Pending<T>>,
    last_output: Option<i32>,
    open_limit: Option<i32>,
}

#[derive(Debug)]
struct Pending<T> {
    hint: i32,
    slots: u16,
    id: T,
}

impl<T> Default for Av2OutputOrder<T> {
    fn default() -> Self {
        Self {
            position: None,
            references: Av2ReferenceState::default(),
            pending: Vec::new(),
            last_output: None,
            open_limit: None,
        }
    }
}

impl<T> Av2OutputOrder<T> {
    /// Discard pending displays and the reference map without emitting output.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Observe a complete TU in decoding order. The closure supplies a producer
    /// ID for a zero-based index into `unit.frames()`. Results have the same
    /// length and order as that slice. The returned IDs are those of the
    /// implicit reconstructions, including a possible current reconstruction
    /// released during a multi-slot update (§7.23).
    ///
    /// A gap, unavailable dependency, conflicting order or unsupported layer
    /// yields None and invalidates the whole inference. An independent CLK
    /// starts a new interval without releasing stale pictures across a gap.
    pub fn observe_unit(
        &mut self,
        unit: &Av2TemporalUnit,
        mut id: impl FnMut(usize) -> T,
    ) -> Option<Vec<Av2ImplicitOutputs<T>>> {
        if !self.position.as_ref().is_some_and(|p| unit.follows(p)) {
            self.reset();
            if unit.frames().first()?.header().obu_type != Kind::ClosedLoopKey {
                return None;
            }
        }
        let mut result = Vec::with_capacity(unit.frames().len());
        for (i, frame) in unit.frames().iter().enumerate() {
            let Some(outputs) = self.advance(frame, i == 0, id(i)) else {
                self.reset();
                return None;
            };
            result.push(outputs);
        }
        if unit.frames().first()?.header().obu_type == Kind::OpenLoopKey {
            // The sole output in this layer is last, including a possible
            // regular output or SEF following a hidden OLK.
            self.open_limit = unit.frames().last()?.info().display_order_hint();
        }
        self.position = Some(unit.position());
        Some(result)
    }

    fn advance(
        &mut self,
        frame: &Av2CodedFrame,
        first: bool,
        id: T,
    ) -> Option<Av2ImplicitOutputs<T>> {
        let header = frame.header();
        let kind = header.obu_type;
        let seq = &frame.config().syntax().prefix;
        let info = frame.info();
        if header.xlayer_id() != 0
            || seq.max_mlayer_id != 0
            || seq.max_tlayer_id != 0
            || info.missing_reference_history()
        {
            return None;
        }
        let hint = info.display_order_hint()?;
        let mut refresh = info.refresh_mask()?;
        let mut result = Av2ImplicitOutputs {
            before: Vec::new(),
            after: Vec::new(),
        };
        if first && kind == Kind::ClosedLoopKey {
            self.release_lower(i32::MAX, &mut result.before);
            self.open_limit = None;
            self.last_output = None;
        } else if first
            && !leading(kind)
            && let Some(limit) = self.open_limit.take()
        {
            // §7.21.5 flushes only frames preceding the OLK's output, before
            // the obsolete pre-OLK and leading slots lose their validity.
            self.release_lower(limit, &mut result.before);
        }
        if info.restricted_prediction_switch == Some(true) {
            // §5.18.2 makes each eligible slot output before restricting its
            // hint. In one layer this releases the whole ordered queue.
            self.release_lower(i32::MAX, &mut result.before);
            self.last_output = None;
        }

        let (available, stored) = self.references.output_transition(frame, first);
        self.pending.retain_mut(|entry| {
            entry.slots &= available;
            entry.slots != 0
        });
        let mut insert = (frame.output() == Av2Output::Implicit).then_some(id);
        while refresh != 0 {
            let bit = 1 << refresh.trailing_zeros();
            refresh &= !bit;
            if let Some(old) = self.pending.iter().find(|p| p.slots & bit != 0) {
                // §7.23 invokes output_frame_buffers(i) before writing slot i.
                let target = old.hint;
                self.release_lower(target + 1, &mut result.before);
                self.release_successive(target, &mut result.before);
            }
            if stored & bit == 0 {
                continue;
            }
            if let Some(id) = insert.take() {
                self.check_hint(hint)?;
                let at = self.pending.partition_point(|p| p.hint < hint);
                self.pending.insert(
                    at,
                    Pending {
                        hint,
                        slots: bit,
                        id,
                    },
                );
            } else if frame.output() == Av2Output::Implicit
                && let Some(entry) = self.pending.iter_mut().find(|p| p.hint == hint)
            {
                // A previous overwrite may already have released this picture.
                entry.slots |= bit;
            }
        }
        if insert.is_some() {
            return None;
        }
        if matches!(
            frame.output(),
            Av2Output::Immediate | Av2Output::ShowExisting
        ) {
            if !seq.monotonic_output_order_flag {
                self.check_hint(hint)?;
            }
            // With an explicit SEF hint, this display does not consume the
            // selected reference's independent implicit output (§7.21.4).
            self.release_lower(hint, &mut result.before);
            self.last_output = Some(hint);
            self.release_successive(hint, &mut result.after);
        }
        Some(result)
    }

    // §7.3.6 requires strictly increasing hints in display order until a
    // new coded sequence or a restricted switch starts another epoch.
    fn check_hint(&self, hint: i32) -> Option<()> {
        (hint >= 0
            && self.last_output.is_none_or(|last| hint > last)
            && !self.pending.iter().any(|p| p.hint == hint))
        .then_some(())
    }

    fn release_lower(&mut self, limit: i32, output: &mut Vec<T>) {
        while self.pending.first().is_some_and(|p| p.hint < limit) {
            let next = self.pending.remove(0);
            self.last_output = Some(next.hint);
            output.push(next.id);
        }
    }

    fn release_successive(&mut self, mut hint: i32, output: &mut Vec<T>) {
        // All hints are restricted to the 29-bit positive display domain.
        while self.pending.first().is_some_and(|p| p.hint == hint + 1) {
            hint += 1;
            self.last_output = Some(hint);
            output.push(self.pending.remove(0).id);
        }
    }
}
