//! H.274 §8.23.2. ACI concerns the target layer in output order.
//! An alpha picture's sample values have a separate lifetime.
use super::VvcSeiSource;
use crate::access::OutputSignals;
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
