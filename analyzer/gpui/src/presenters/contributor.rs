use gpui::{AnyElement, App, Window};

use crate::{components::slots::StageSlotContribution, presenters::registry::StageRenderContext};

/// Composable decorator allowing specific structures or cross-cutting features (e.g. A/B diff,
/// codec hints, RTP stats) to inject widgets into [`crate::components::slots::StageShell`] slots
/// without subclassing or modifying base [`crate::presenters::StagePresenter`]s.
pub trait StageContributor: Send + Sync {
    fn id(&self) -> &'static str;

    /// Optional detail for the same selection. A provider can expose
    /// frame-level facts even when it has no navigation controls to add.
    fn inspect(
        &self,
        _ctx: &StageRenderContext<'_>,
        _layout: crate::design::layout::InspectorLayout,
        _cx: &App,
    ) -> Option<AnyElement> {
        None
    }

    fn contribute(
        &self,
        ctx: &StageRenderContext<'_>,
        window: &mut Window,
        cx: &mut App,
    ) -> Vec<StageSlotContribution>;
}
