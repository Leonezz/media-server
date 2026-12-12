use gpui::{App, Window};

use crate::{presenters::registry::StageRenderContext, slots::StageSlotContribution};

/// Composable decorator allowing specific structures or cross-cutting features (e.g. A/B diff,
/// codec hints, RTP stats) to inject widgets into Zone 3 [`crate::slots::StageShell`] slots
/// without subclassing or modifying base [`crate::presenters::StagePresenter`]s.
pub trait StageContributor: Send + Sync {
    #[allow(dead_code)]
    fn id(&self) -> &'static str;

    fn contribute(
        &self,
        ctx: &StageRenderContext<'_>,
        window: &mut Window,
        cx: &mut App,
    ) -> Vec<StageSlotContribution>;
}
