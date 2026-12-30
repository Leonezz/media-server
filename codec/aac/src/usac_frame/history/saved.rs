//! A single predecessor, without raw payloads, coefficients, pre-roll
//! children, SBR envelopes or a chain of earlier frames.
use std::sync::Arc;

use super::{
    ChannelState, Division, FrameContext, FrameEnd, FrameLayout, LpcFilter, Model, MpsHistory,
    Previous, SbrHistory, Side, Slot, UsacConfig, UsacFrame,
};
use crate::{
    mpeg4_configuration::usac_specific_config::StereoConfig, usac_frame::spectral::CarriedModel,
};

/// Retained syntax for the next access unit. Known modes and individual
/// channels survive partial reads, without promoting an AU to a reset point.
pub struct SyntaxHistory {
    pub(super) layout: Arc<FrameLayout>,
    pub(super) end: FrameEnd,
    pub(super) slots: Box<[SavedSlot]>,
}

/// A complete set of channel models for the PCM decoder. These do not
/// include the decoder's prediction, overlap or noise state.
pub struct SynthesisHistory(pub(super) SyntaxHistory);

pub(super) struct SavedSlot {
    first: ChannelState<CarriedModel, Box<LpcFilter>>,
    second: ChannelState<CarriedModel, Box<LpcFilter>>,
    pub(super) sbr: Option<Box<SbrHistory>>,
    pub(super) mps: Option<Box<MpsHistory>>,
}

impl<M, L> ChannelState<M, L> {
    fn map_models<'a, T, U>(
        &'a self,
        map: impl FnOnce(&'a M) -> T,
        terminal: impl FnOnce(&'a L) -> U,
    ) -> ChannelState<T, U> {
        match self {
            Self::Unknown => ChannelState::Unknown,
            Self::Pending(mode) => ChannelState::Pending(*mode),
            Self::Fd { info, window } => ChannelState::Fd {
                info: *info,
                window: window.as_ref().map(map),
            },
            Self::Lpd { last, window, lpc4 } => ChannelState::Lpd {
                last: *last,
                lpc4: lpc4.as_ref().map(terminal),
                window: window.as_ref().map(map),
            },
        }
    }

    pub(in crate::usac_frame) fn complete_core(&self) -> bool {
        matches!(
            self,
            Self::Fd {
                window: Some(_),
                ..
            } | Self::Lpd {
                window: Some(_),
                lpc4: Some(_),
                ..
            } | Self::Lpd {
                last: Division::Acelp,
                lpc4: Some(_),
                ..
            }
        )
    }
}

impl SavedSlot {
    pub(super) fn history(&self, side: Side) -> Previous<'_> {
        match side {
            Side::First => &self.first,
            Side::Second => &self.second,
        }
        .map_models(Model::Carried, Box::as_ref)
    }

    fn complete(&self, slot: &Slot) -> bool {
        match slot {
            Slot::Extension { .. } => true,
            Slot::Single(_) | Slot::Lfe => self.first.complete_core(),
            Slot::Pair(pair) => {
                self.first.complete_core()
                    && (pair.mps212_config.is_none() || self.mps.is_some())
                    && (pair.stereo_config_index == Some(StereoConfig::MonoMps)
                        || self.second.complete_core())
            }
        }
    }
}

impl UsacFrame {
    /// Apply the same binding and channel selection as `with_previous`.
    /// Only the caller knows whether two packets are contiguous.
    pub fn syntax_history(&self, config: &UsacConfig) -> Option<SyntaxHistory> {
        let ctx = FrameContext::new(config).with_previous(self);
        ctx.previous?;
        let slots = (0..self.elements.len())
            .map(|index| {
                let core = ctx.core(index);
                let save = |side| {
                    core.history(side)
                        .map_models(|model| model.carry(), |filter| Box::new((*filter).clone()))
                };
                SavedSlot {
                    first: save(Side::First),
                    second: save(Side::Second),
                    sbr: ctx.sbr(index).map(Box::new),
                    mps: ctx.mps(index).map(Box::new),
                }
            })
            .collect();
        Some(SyntaxHistory {
            layout: Arc::clone(&self.layout),
            end: self.end,
            slots,
        })
    }

    /// FD and TCX require the last arithmetic model. All LPD endings
    /// also require a terminal LPC filter.
    /// The caller checks transitions and owns the signal history.
    pub fn synthesis_history(&self, config: &UsacConfig) -> Option<SynthesisHistory> {
        if self.missing_synthesis_history(true).is_some() {
            return None;
        }
        // An intact tail cannot certify earlier blocks or the other
        // side of a pair. Check the entire frame before saving it.
        config.check_synthesis().ok()?;
        self.check_tools(FrameContext::new(config)).ok()?;
        let saved = self.syntax_history(config)?;
        saved
            .slots
            .iter()
            .zip(&self.layout.slots)
            .all(|(state, slot)| state.complete(slot))
            .then_some(SynthesisHistory(saved))
    }
}
