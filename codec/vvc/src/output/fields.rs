//! H.274 §§3.47 and 8.16.2. Only actual DPB releases establish
//! consecutive pictures in the output order of one CLVS.
use super::{OutputError, OutputResult, VvcOrderSignal};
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
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Queued {
    slot: usize,
    signal: Signal,
}

/// At most one active slot per layer and one retired slot per pending
/// DPB picture. A layer-only CLVSS can leave older pictures queued.
#[derive(Clone, Debug)]
pub(super) struct Pairs<T>(Vec<Option<Clvs<T>>>);

impl<T> Default for Pairs<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T: Copy> Pairs<T> {
    fn active(&self, layer: VvcLayerId) -> Option<usize> {
        self.0
            .iter()
            .position(|s| s.as_ref().is_some_and(|s| s.layer == layer && !s.ended))
    }

    pub(super) fn queue(&mut self, layer: VvcLayerId, signal: Signal) -> Option<Queued> {
        let slot = match self.active(layer) {
            Some(slot) => slot,
            None if matches!(signal, Signal::Frame) => return None,
            None => {
                let i = self.0.iter().position(Option::is_none).unwrap_or_else(|| {
                    self.0.push(None);
                    self.0.len() - 1
                });
                self.0[i] = Some(Clvs {
                    layer,
                    ended: false,
                    queued: 0,
                    previous: Previous::Closed,
                });
                i
            }
        };
        self.0[slot].as_mut().expect("active CLVS").queued += 1;
        Some(Queued { slot, signal })
    }

    pub(super) fn release(
        &mut self,
        id: T,
        Queued { slot, signal }: Queued,
    ) -> OutputResult<T, ()> {
        let clvs = self.0[slot].as_mut().expect("queued CLVS");
        clvs.previous = clvs.previous.release(id, signal)?;
        clvs.queued -= 1;
        if clvs.ended && clvs.queued == 0 {
            clvs.previous.close()?;
            self.0[slot] = None;
        }
        Ok(())
    }

    pub(super) fn end_layer(&mut self, layer: VvcLayerId) -> OutputResult<T, ()> {
        if let Some(slot) = self.active(layer) {
            let clvs = self.0[slot].as_mut().expect("active CLVS");
            clvs.ended = true;
            if clvs.queued == 0 {
                clvs.previous.close()?;
                self.0[slot] = None;
            }
        }
        Ok(())
    }

    pub(super) fn finish(&mut self, discard: bool) -> OutputResult<T, ()> {
        if !discard {
            for clvs in self.0.iter().flatten() {
                debug_assert_eq!(clvs.queued, 0);
                clvs.previous.close()?;
            }
        }
        self.0.clear();
        Ok(())
    }
}
