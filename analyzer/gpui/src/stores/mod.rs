pub mod engine_store;
pub mod viewport;

use analyzer_app::AppCommand;
use gpui::{App, Entity, Window};

pub use engine_store::EngineStore;
pub use viewport::{ViewportStore, compute_timeline_layout};

/// Shared command dispatcher bundle injected into GPUI panels and presenters.
#[derive(Clone)]
pub struct AppServices {
    pub engine: Entity<EngineStore>,
    pub viewport: Entity<ViewportStore>,
}

impl AppServices {
    pub fn dispatch(&self, cmd: AppCommand, window: Option<&mut Window>, cx: &mut App) {
        let channel_view = self.viewport.read(cx).channel_view;
        self.engine.update(cx, |store, cx| {
            store.dispatch(cmd, channel_view, window, cx);
        });
    }
}
