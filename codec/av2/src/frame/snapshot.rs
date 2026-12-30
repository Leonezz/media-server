//! Bounded sharing of the reference metadata used for contextual inspection.

use std::{fmt, sync::Arc};

use super::{Av2ReferenceState, ReferencePicture};

const MAX_DELTAS: u8 = 31;

/// Immutable reference state of one extended layer immediately before a frame.
/// Does not retain the source OBU, the producer IDs or decoded pixels.
#[derive(Clone)]
pub struct Av2ReferenceSnapshot(Arc<Step>);

// Store the actual changes, including invalidations. A normal frame writes one
// picture, sometimes into several slots. A transition with multiple distinct
// new values, or an open-refresh change, starts a new checkpoint.
enum Step {
    Full(Box<Av2ReferenceState>),
    Delta {
        previous: Av2ReferenceSnapshot,
        depth: u8,
        layers: Option<super::ParameterLayers>,
        known: u16,
        clear: u16,
        set: u16,
        picture: Option<ReferencePicture>,
    },
}

impl fmt::Debug for Av2ReferenceSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Av2ReferenceSnapshot")
            .field("depth", &self.depth())
            .finish_non_exhaustive()
    }
}

impl Av2ReferenceSnapshot {
    pub(super) fn new(state: &Av2ReferenceState) -> Self {
        Self(Arc::new(Step::Full(Box::new(state.clone()))))
    }

    fn depth(&self) -> u8 {
        match &*self.0 {
            Step::Full(_) => 0,
            Step::Delta { depth, .. } => *depth,
        }
    }

    pub(super) fn advance(&mut self, before: &Av2ReferenceState, after: &Av2ReferenceState) {
        if before == after {
            return;
        }
        let depth = self.depth();
        if depth == MAX_DELTAS || before.open_refresh != after.open_refresh {
            *self = Self::new(after);
            return;
        }
        let mut clear = 0;
        let mut set = 0;
        let mut picture = None;
        for (i, (old, new)) in before.slots.iter().zip(after.slots.iter()).enumerate() {
            if old == new {
                continue;
            }
            if let Some(value) = *new {
                if picture.is_some_and(|v| v != value) {
                    *self = Self::new(after);
                    return;
                }
                picture = Some(value);
                set |= 1 << i;
            } else {
                clear |= 1 << i;
            }
        }
        *self = Self(Arc::new(Step::Delta {
            previous: self.clone(),
            depth: depth + 1,
            layers: after.layers,
            known: after.known,
            clear,
            set,
            picture,
        }));
    }

    /// Materialize the state without reading any earlier frame or tile data.
    pub fn restore(&self) -> Av2ReferenceState {
        let mut state = Av2ReferenceState::default();
        self.apply(&mut state);
        state
    }

    fn apply(&self, state: &mut Av2ReferenceState) {
        match &*self.0 {
            Step::Full(full) => state.clone_from(full),
            Step::Delta {
                previous,
                layers,
                known,
                clear,
                set,
                picture,
                ..
            } => {
                previous.apply(state);
                state.layers = *layers;
                state.known = *known;
                let mut changed = clear | set;
                while changed != 0 {
                    let i = changed.trailing_zeros();
                    state.slots[i as usize] = if set & (1 << i) != 0 { *picture } else { None };
                    changed &= changed - 1;
                }
            }
        }
    }

    /// Heap storage for this entry, including the Arc counters. Charge once
    /// for each step when retaining the entire index in decoding order.
    pub fn heap_bytes(&self) -> usize {
        size_of::<Step>()
            + 2 * size_of::<usize>()
            + if matches!(&*self.0, Step::Full(_)) {
                size_of::<Av2ReferenceState>()
            } else {
                0
            }
    }
}
