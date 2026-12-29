//! H.274 §§8.5.2 and 8.30.3.1. Only declarations outside processing
//! order nesting describe the implicit single-stage alternative. The
//! DPB retains their sources, never the coefficient tables or NALs.
use super::VvcSeiSource;
use crate::access::OutputSignals;
use codec_h26x::VvcFilmGrainSignal;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcFilmGrainState {
    /// A whole-picture declaration. Does not imply synthesis or the
    /// selection of a particular processing chain by a display device.
    Signalled { persistent: bool },
    /// An explicit cancellation, reported on that picture only.
    Cancelled,
    /// A local update covered only part of the picture. A later
    /// whole-picture update or a new CLVS restores a known state.
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcFilmGrainOutput<T> {
    /// The picture actually released. Can differ from source.id.
    pub id: T,
    /// Original local or inherited declaration in its complete AU.
    pub source: VvcSeiSource<T>,
    pub state: VvcFilmGrainState,
}

impl VvcFilmGrainState {
    pub(super) fn capture(input: OutputSignals<'_>) -> Option<(usize, u32, Self)> {
        let (nal, offset, signal) = input.grain?;
        let state = match signal {
            None => Self::Unknown,
            Some(VvcFilmGrainSignal::Cancelled) => Self::Cancelled,
            Some(VvcFilmGrainSignal::Model { persistent, .. }) => Self::Signalled { persistent },
            Some(VvcFilmGrainSignal::Ignored) => return None,
        };
        Some((nal, offset, state))
    }

    pub(super) fn persists(self) -> bool {
        matches!(self, Self::Signalled { persistent: true } | Self::Unknown)
    }
}
