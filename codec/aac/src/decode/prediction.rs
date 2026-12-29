//! Per-stream prediction and the staged changes for one raw data block.
//! Main updates spectral registers. LTP reads reconstructed time samples
//! and a windowed IMDCT tail, and commits after overlap-add.

mod ltp;
mod main;

use super::{AacCoreConfig, ChannelEvidence, DecodeError, Decoder, Overlap, SynthesisMode};

pub(super) use main::MissingLines;

/// Speaker indices survive PCE reordering. A CCE has its own tag namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PredictionSource {
    Output(u8),
    Coupling(u8),
}

impl std::fmt::Display for PredictionSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Output(index) => write!(f, "channel {index}"),
            Self::Coupling(tag) => write!(f, "coupling element {tag}"),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Origin {
    StreamStart,
    AfterLoss,
}

/// Independent coupling has a separate lifetime per instance tag.
/// Keep the completed LTP samples with the overlap from the same block.
pub(super) struct CouplingTail {
    pub(super) overlap: Overlap,
    signal: Option<ltp::Signal>,
}

pub(super) enum History {
    Inactive,
    Main(main::History),
    Ltp(ltp::History),
}

impl History {
    pub(super) fn new(config: AacCoreConfig, origin: Origin) -> Self {
        if config.is_main() {
            Self::Main(main::History::new(origin))
        } else if config.is_ltp() {
            Self::Ltp(ltp::History::new(origin))
        } else {
            Self::Inactive
        }
    }
}

pub(super) enum Update<'a> {
    Inactive,
    Main(main::Update<'a>),
    Ltp(ltp::Update<'a>),
}

impl<'a> Update<'a> {
    pub(super) fn new(decoder: &'a Decoder, mode: SynthesisMode) -> Self {
        match &decoder.predictors {
            History::Inactive => Self::Inactive,
            History::Main(previous) => Self::Main(main::Update::new(decoder.config, previous)),
            History::Ltp(previous) => Self::Ltp(ltp::Update::new(previous, decoder, mode)),
        }
    }

    /// Only Main runs between M/S and intensity stereo reconstruction.
    pub(super) fn main(&mut self) -> Option<&mut main::Update<'a>> {
        match self {
            Self::Main(update) => Some(update),
            _ => None,
        }
    }

    pub(super) fn coupling(&mut self, ch: &mut ChannelEvidence) -> Result<(), DecodeError> {
        match self {
            Self::Inactive => Ok(()),
            Self::Main(update) => update.coupling(ch),
            Self::Ltp(update) => update.apply(PredictionSource::Coupling(ch.channel), ch),
        }
    }

    /// Non-scalable LTP runs on each channel after both stereo tools.
    pub(super) fn long_term(&mut self, ch: &mut ChannelEvidence) -> Result<(), DecodeError> {
        if let Self::Ltp(update) = self {
            update.apply(PredictionSource::Output(ch.channel), ch)?;
        }
        Ok(())
    }

    pub(super) fn coupling_tail(
        &self,
        ch: &ChannelEvidence,
        overlap: Overlap,
    ) -> Result<CouplingTail, DecodeError> {
        let signal = match self {
            Self::Ltp(update) => Some(update.signal(PredictionSource::Coupling(ch.channel), ch)?),
            _ => None,
        };
        Ok(CouplingTail { overlap, signal })
    }

    pub(super) fn finish(
        self,
        mode: SynthesisMode,
        channels: &[ChannelEvidence],
    ) -> Result<History, DecodeError> {
        match self {
            Self::Inactive => Ok(History::Inactive),
            Self::Main(update) => update.finish(mode).map(History::Main),
            Self::Ltp(update) => update.finish(channels).map(History::Ltp),
        }
    }
}
