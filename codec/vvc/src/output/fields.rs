//! H.274 §§3.47, 8.5.2, 8.16.2 and 8.33.2. Field pairs, film grain
//! declarations and object identities share a CLVS lifetime.
use super::{OutputError, OutputResult, VvcOrderSignal, VvcOutputBatch, film_grain, masks};
use crate::VvcLayerId;
use codec_h26x::VvcFieldInfo;

#[derive(Clone, Copy, Debug)]
pub(super) enum Signal {
    Frame,
    Partial,
    Whole(usize, VvcFieldInfo),
}

impl Signal {
    pub(super) fn new(fields: bool, signal: Option<(usize, VvcFieldInfo)>) -> Self {
        match (fields, signal) {
            (false, _) => Self::Frame,
            (true, None) => Self::Partial,
            (true, Some((index, info))) => Self::Whole(index, info),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Previous<T> {
    // At a proven start, or immediately after a picture with no open pair.
    Closed,
    // No whole-picture FFI. Neither parity nor direction is provable.
    Partial,
    First { bottom: bool, id: T, nal: usize },
}

impl<T: Copy> Previous<T> {
    fn close(self) -> OutputResult<T, ()> {
        match self {
            Self::First { id, nal, .. } => Err(OutputError::Signal {
                id,
                signal: VvcOrderSignal::FieldPair(nal),
                reason: "field has no matching next field in output order",
            }),
            _ => Ok(()),
        }
    }

    fn release(self, id: T, signal: Signal) -> OutputResult<T, Self> {
        if let Signal::Whole(nal, info) = signal {
            let bottom = info.ffi_bottom_field_flag;
            match info.ffi_paired_with_next_field_flag {
                Some(false) => {
                    return match self {
                        Self::Partial => Ok(Self::Closed),
                        Self::First { bottom: first, .. } if first != bottom => Ok(Self::Closed),
                        _ => Err(OutputError::Signal {
                            id,
                            signal: VvcOrderSignal::FieldPair(nal),
                            reason: "field has no matching preceding field in output order",
                        }),
                    };
                }
                Some(true) => {
                    self.close()?;
                    return Ok(Self::First { bottom, id, nal });
                }
                None => {}
            }
        } else if matches!(signal, Signal::Partial) {
            return Ok(Self::Partial);
        }
        self.close()?;
        Ok(Self::Closed)
    }
}

#[derive(Clone, Debug)]
struct Clvs<T> {
    layer: VvcLayerId,
    ended: bool,
    queued: usize,
    previous: Previous<T>,
    grain: film_grain::History<T>,
    masks: Option<Box<masks::History<T>>>,
}

#[derive(Clone, Debug)]
pub(super) struct Queued {
    slot: usize,
    signal: Signal,
    grain: film_grain::Queued,
    masks: masks::Queued,
}

/// At most one active slot per layer and one retired slot per pending
/// DPB picture. A layer-only CLVSS can leave older pictures queued.
#[derive(Clone, Debug)]
pub(super) struct Histories<T> {
    slots: Vec<Option<Clvs<T>>>,
    budget: masks::Budget,
}

impl<T> Default for Histories<T> {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            budget: masks::Budget::default(),
        }
    }
}

impl<T: Copy> Histories<T> {
    fn active(&self, layer: VvcLayerId) -> Option<usize> {
        self.slots
            .iter()
            .position(|s| s.as_ref().is_some_and(|s| s.layer == layer && !s.ended))
    }

    pub(super) fn queue(
        &mut self,
        layer: VvcLayerId,
        signal: Signal,
        input: crate::access::OutputSignals<'_>,
    ) -> Queued {
        // Even an unannotated frame can follow a later-decoded update
        // in output order. Pin its slot now, before a layer-only restart.
        let slot = match self.active(layer) {
            Some(slot) => slot,
            None => {
                let i = self
                    .slots
                    .iter()
                    .position(Option::is_none)
                    .unwrap_or_else(|| {
                        self.slots.push(None);
                        self.slots.len() - 1
                    });
                self.slots[i] = Some(Clvs {
                    layer,
                    ended: false,
                    queued: 0,
                    previous: Previous::Closed,
                    grain: None,
                    masks: None,
                });
                i
            }
        };
        self.slots[slot].as_mut().expect("active CLVS").queued += 1;
        Queued {
            slot,
            signal,
            grain: film_grain::Queued::capture(input),
            masks: masks::Queued::capture(input.masks, layer, &mut self.budget),
        }
    }

    pub(super) fn release(
        &mut self,
        id: T,
        Queued {
            slot,
            signal,
            grain,
            masks,
        }: Queued,
        batch: &mut VvcOutputBatch<T>,
    ) -> OutputResult<T, ()> {
        let clvs = self.slots[slot].as_mut().expect("queued CLVS");
        clvs.previous = clvs.previous.release(id, signal)?;
        masks.release(
            id,
            &mut clvs.masks,
            &mut self.budget,
            &mut batch.object_masks,
        )?;
        grain.release(id, &mut clvs.grain, &mut batch.film_grain);
        clvs.queued -= 1;
        if clvs.ended && clvs.queued == 0 {
            self.close(slot)?;
        }
        Ok(())
    }

    pub(super) fn end_layer(&mut self, layer: VvcLayerId) -> OutputResult<T, ()> {
        if let Some(slot) = self.active(layer) {
            let clvs = self.slots[slot].as_mut().expect("active CLVS");
            clvs.ended = true;
            if clvs.queued == 0 {
                self.close(slot)?;
            }
        }
        Ok(())
    }

    fn close(&mut self, slot: usize) -> OutputResult<T, ()> {
        let clvs = self.slots[slot].take().expect("active or queued CLVS");
        clvs.previous.close()?;
        if let Some(history) = clvs.masks {
            history.retire(&mut self.budget);
        }
        Ok(())
    }

    pub(super) fn finish(&mut self, discard: bool) -> OutputResult<T, ()> {
        if !discard {
            for clvs in self.slots.iter().flatten() {
                debug_assert_eq!(clvs.queued, 0);
                clvs.previous.close()?;
            }
        }
        self.slots.clear();
        self.budget = masks::Budget::default();
        Ok(())
    }
}
