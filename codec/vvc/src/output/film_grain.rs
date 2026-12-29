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

pub(super) type History<T> = Option<(VvcSeiSource<T>, VvcFilmGrainState)>;

#[derive(Clone, Copy, Debug)]
pub(super) struct Queued {
    local: Option<(usize, u32, VvcFilmGrainState)>,
}

impl Queued {
    pub(super) fn capture(input: OutputSignals<'_>) -> Self {
        let local = input.grain.and_then(|(nal, offset, signal)| {
            let state = match signal {
                None => VvcFilmGrainState::Unknown,
                Some(VvcFilmGrainSignal::Cancelled) => VvcFilmGrainState::Cancelled,
                Some(VvcFilmGrainSignal::Model { persistent, .. }) => {
                    VvcFilmGrainState::Signalled { persistent }
                }
                Some(VvcFilmGrainSignal::Ignored) => return None,
            };
            Some((nal, offset, state))
        });
        Self { local }
    }

    pub(super) fn release<T: Copy>(
        self,
        id: T,
        history: &mut History<T>,
        events: &mut Vec<VvcFilmGrainOutput<T>>,
    ) {
        let (source, state) = if let Some((nal, rbsp_offset, state)) = self.local {
            let source = VvcSeiSource {
                id,
                nal,
                rbsp_offset,
            };
            // Even a one-picture model terminates the previous one.
            // A partial declaration cannot prove a new whole-picture model.
            *history = matches!(
                state,
                VvcFilmGrainState::Signalled { persistent: true } | VvcFilmGrainState::Unknown
            )
            .then_some((source, state));
            (source, state)
        } else if let Some(active) = *history {
            active
        } else {
            return;
        };
        events.push(VvcFilmGrainOutput { id, source, state });
    }
}
