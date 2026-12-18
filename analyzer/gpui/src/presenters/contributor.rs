use gpui::{App, Window};

use crate::{components::slots::StageSlotContribution, presenters::registry::StageRenderContext};

/// Composable decorator allowing specific structures or cross-cutting features (e.g. A/B diff,
/// codec hints, RTP stats) to inject widgets into [`crate::components::slots::StageShell`] slots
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
