//! Only the last physical FD window contributes to the next arithmetic
//! model. Keep its contexts, not the spectral pairs, payloads or pre-roll.
use super::{
    CoreContext, FrameContext, FrameEnd, FrameLayout, IcsInfo, Model, Previous, Side, Slot,
    UsacConfig, UsacFrame,
};
use crate::usac_frame::spectral::CarriedModel;
use std::sync::Arc;

/// Syntax history for a complete frequency-domain AU without SBR.
/// Binding to a stream, generation and uninterrupted sequence is the
/// caller's responsibility. This does not contain overlap or PCM state.
pub struct FdHistory {
    pub(super) layout: Arc<FrameLayout>,
    pub(super) slots: Box<[FdSlot]>,
}

pub(super) enum FdSlot {
    Extension,
    Single(Window),
    Pair(Window, Window),
}

pub(super) struct Window {
    info: IcsInfo,
    model: CarriedModel,
}

impl Window {
    fn save(context: CoreContext<'_>, side: Side) -> Option<Self> {
        let Previous::Fd {
            info,
            window: Some(model),
        } = context.history(side)
        else {
            return None;
        };
        Some(Self {
            info,
            model: model.carry(),
        })
    }
}

impl FdSlot {
    pub(super) fn history(&self, side: Side) -> Previous<'_> {
        let saved = match (self, side) {
            (Self::Single(window) | Self::Pair(window, _), Side::First) => window,
            (Self::Pair(_, window), Side::Second) => window,
            (Self::Extension, _) | (Self::Single(_), Side::Second) => return Previous::Unknown,
        };
        Previous::Fd {
            info: saved.info,
            window: Some(Model::Carried(&saved.model)),
        }
    }
}

impl UsacFrame {
    /// Capture all channels or none. Partial observations, LPD transitions
    /// and SBR continuations require the full `with_previous` path.
    pub fn fd_history(&self, config: &UsacConfig) -> Option<FdHistory> {
        if self.end != FrameEnd::Aligned || config.frame_length().has_sbr() {
            return None;
        }
        let ctx = FrameContext::new(config).with_previous(self);
        ctx.previous?;
        let mut slots = Vec::with_capacity(self.elements.len());
        for (index, slot) in self.layout.slots.iter().enumerate() {
            let core = ctx.core(index);
            slots.push(match slot {
                Slot::Extension { .. } => FdSlot::Extension,
                Slot::Single(_) | Slot::Lfe => FdSlot::Single(Window::save(core, Side::First)?),
                Slot::Pair(_) => FdSlot::Pair(
                    Window::save(core, Side::First)?,
                    Window::save(core, Side::Second)?,
                ),
            });
        }
        Some(FdHistory {
            layout: Arc::clone(&self.layout),
            slots: slots.into_boxed_slice(),
        })
    }
}
