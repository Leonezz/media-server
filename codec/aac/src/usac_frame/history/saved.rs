//! A single predecessor, without raw payloads, coefficients, pre-roll
//! children, SBR envelopes or a chain of earlier frames.
use std::sync::Arc;

use super::{
    ChannelState, FrameContext, FrameEnd, FrameLayout, LpcFilter, Model, Previous, SbrHistory,
    Side, Slot, UsacConfig, UsacFrame,
};
use crate::usac_frame::spectral::CarriedModel;

/// Retained syntax for the next access unit. Known modes and individual
/// channels survive partial reads, without promoting an AU to a reset point.
pub struct SyntaxHistory {
    pub(super) layout: Arc<FrameLayout>,
    pub(super) end: FrameEnd,
    pub(super) slots: Box<[SavedSlot]>,
}

/// A complete set of FD models for the PCM decoder. These do not
/// include the decoder's prediction, overlap or noise state.
pub struct FdHistory(pub(super) SyntaxHistory);

pub(super) struct SavedSlot {
    first: ChannelState<CarriedModel, Box<LpcFilter>>,
    second: ChannelState<CarriedModel, Box<LpcFilter>>,
    pub(super) sbr: Option<Box<SbrHistory>>,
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

    fn complete_fd(&self) -> bool {
        matches!(
            self,
            Self::Fd {
                window: Some(_),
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

    fn complete_fd(&self, slot: &Slot) -> bool {
        match slot {
            Slot::Extension { .. } => true,
            Slot::Single(_) | Slot::Lfe => self.first.complete_fd(),
            Slot::Pair(_) => self.first.complete_fd() && self.second.complete_fd(),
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
                }
            })
            .collect();
        Some(SyntaxHistory {
            layout: Arc::clone(&self.layout),
            end: self.end,
            slots,
        })
    }

    /// Each FD channel needs a model. A complete eSBR frame also carries its
    /// syntax state. The caller checks tool support and owns the QMF history.
    pub fn fd_history(&self, config: &UsacConfig) -> Option<FdHistory> {
        if self.end != FrameEnd::Aligned {
            return None;
        }
        let saved = self.syntax_history(config)?;
        saved
            .slots
            .iter()
            .zip(&self.layout.slots)
            .all(|(state, slot)| state.complete_fd(slot))
            .then_some(FdHistory(saved))
    }
}
