//! H.274 §8.23.2. ACI concerns the target layer in output order.
//! An alpha picture's sample values have a separate lifetime.
use super::VvcSeiSource;
use crate::{VvcLayerId, access::OutputSignals};
use codec_h26x::{VvcAlphaChannel, VvcAlphaSignal};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcAlphaState {
    /// Whole-picture interpretation, with the original signalled fields.
    /// Does not identify a foreground, background or alpha sample plane.
    Signalled(VvcAlphaChannel),
    /// An explicit cancellation, reported on the target picture only.
    Cancelled,
    /// A subpicture update prevents a whole-picture interpretation.
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcAlphaOutput<T> {
    /// The picture actually released, possibly after a long DPB delay.
    pub id: T,
    /// Local or inherited ACI source. For Unknown, this identifies a
    /// partial update and does not imply whole-picture coverage.
    pub source: VvcSeiSource<T>,
    pub state: VvcAlphaState,
}

impl VvcAlphaState {
    pub(super) fn capture(input: OutputSignals<'_>) -> Option<(usize, u32, Self)> {
        let (nal, offset, update) = input.alpha?;
        let state = match update {
            None => Self::Unknown,
            Some(VvcAlphaSignal::Cancelled) => Self::Cancelled,
            Some(VvcAlphaSignal::Signalled(info)) => Self::Signalled(info),
        };
        Some((nal, offset, state))
    }

    pub(super) fn persists(self) -> bool {
        !matches!(self, Self::Cancelled)
    }
}

/// An Alpha picture actually output in an OLS with all its declared
/// primary layers. These are identities, never retained pixel buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcAlphaSamples<T> {
    /// The original auxiliary picture, independent of any ACI carrier.
    pub id: T,
    pub layer_id: VvcLayerId,
    primaries: u64,
}

impl<T> VvcAlphaSamples<T> {
    /// All explicitly associated primary layer IDs, in ascending order.
    pub fn associated_primary_layers(&self) -> impl Iterator<Item = VvcLayerId> + '_ {
        (0..=VvcLayerId::MAX_ASSIGNED)
            .filter(|id| self.primaries & (1u64 << id) != 0)
            .map(|id| VvcLayerId::try_from(id).expect("assigned layer"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcAlphaSampleEnd<T> {
    /// The next actual output in the same auxiliary layer.
    ReplacedBy(T),
    /// The named CLVS ended in the auxiliary or an associated primary layer.
    EndOfClvs(VvcLayerId),
    EndOfBitstream,
}

/// H.274 §§3.47–48, 8.23.2 and H.266 §§C.4, C.5.2.4. Pictures in
/// one AU share an output time even though the DPB releases them in layer
/// order. These events make no choice of samples for a primary picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcAlphaSampleEvent<T> {
    /// An output can be followed immediately by Ended if its associated
    /// CLVS already finished while the picture was queued.
    Activated(VvcAlphaSamples<T>),
    Ended {
        samples: VvcAlphaSamples<T>,
        reason: VvcAlphaSampleEnd<T>,
    },
}

use VvcAlphaSampleEnd::{EndOfBitstream, EndOfClvs, ReplacedBy};
use VvcAlphaSampleEvent::{Activated, Ended};

fn ending(layer: VvcLayerId, primaries: u64, ends: u64) -> Option<VvcLayerId> {
    let affected = (primaries | (1u64 << layer.get())) & ends;
    if affected == 0 {
        return None;
    }
    // Multiple CLVSs can end together. One proven reason suffices.
    VvcLayerId::try_from(affected.trailing_zeros() as u8).ok()
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Queued {
    primaries: u64,
    ended_by: Option<VvcLayerId>,
}

impl Queued {
    pub(super) fn capture(input: OutputSignals<'_>) -> Self {
        Self {
            primaries: input.alpha_primaries,
            ended_by: None,
        }
    }

    pub(super) fn close(&mut self, layer: VvcLayerId, ends: u64) {
        if self.primaries != 0 && self.ended_by.is_none() {
            self.ended_by = ending(layer, self.primaries, ends);
        }
    }
}

/// At most one identity per auxiliary layer. No sample or SEI payload
/// survives here, and no ACI update can terminate these lifetimes.
#[derive(Clone, Debug)]
pub(super) struct Samples<T>(Vec<VvcAlphaSamples<T>>);

impl<T> Default for Samples<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T: Copy> Samples<T> {
    pub(super) fn release(
        &mut self,
        layer: VvcLayerId,
        id: T,
        queued: Queued,
        output: &mut Vec<VvcAlphaSampleEvent<T>>,
    ) {
        if let Some(i) = self.0.iter().position(|s| s.layer_id == layer) {
            output.push(Ended {
                samples: self.0.remove(i),
                reason: ReplacedBy(id),
            });
        }
        if queued.primaries == 0 {
            return;
        }
        let samples = VvcAlphaSamples {
            id,
            layer_id: layer,
            primaries: queued.primaries,
        };
        output.push(Activated(samples));
        if let Some(ended) = queued.ended_by {
            output.push(Ended {
                samples,
                reason: EndOfClvs(ended),
            });
        } else {
            self.0.push(samples);
        }
    }

    pub(super) fn close(&mut self, ends: u64, output: &mut Vec<VvcAlphaSampleEvent<T>>) {
        self.0.retain(|&samples| {
            let Some(layer) = ending(samples.layer_id, samples.primaries, ends) else {
                return true;
            };
            output.push(Ended {
                samples,
                reason: EndOfClvs(layer),
            });
            false
        });
    }

    pub(super) fn finish(&mut self, output: &mut Vec<VvcAlphaSampleEvent<T>>) {
        output.extend(self.0.drain(..).map(|samples| Ended {
            samples,
            reason: EndOfBitstream,
        }));
    }
}
