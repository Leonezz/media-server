mod audio_context;
pub mod engine_store;
mod playback;
pub(crate) mod previews;
mod video_preview;
pub mod viewport;

use std::collections::{HashMap, HashSet};

use analyzer_app::{AppCommand, SessionId, SessionState, WorkspaceEngine};
use analyzer_core::SourceId;
use gpui::{App, Entity, Window};

pub use audio_context::AudioContextStore;
pub use engine_store::EngineStore;
pub(crate) use playback::{ListenChannel, MonitorMode, PlaybackStatus};
pub(crate) use video_preview::VideoPreview;
pub use viewport::ViewportStore;

/// Shared command dispatcher bundle injected into GPUI panels and presenters.
#[derive(Clone)]
pub struct AppServices {
    pub engine: Entity<EngineStore>,
    pub viewport: Entity<ViewportStore>,
    pub audio_context: Entity<AudioContextStore>,
    pub(crate) video_preview: Entity<VideoPreview>,
    pub(crate) previews: Entity<previews::Previews>,
}

impl AppServices {
    pub fn dispatch(&self, cmd: AppCommand, window: Option<&mut Window>, cx: &mut App) {
        self.engine.update(cx, |store, cx| {
            store.dispatch(cmd, window, cx);
        });
    }
}

/// Both membership and content must preserve the old prefix before a view
/// can append. A skipped publication, filter change or late repair rebuilds it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ViewRevision {
    session: SessionId,
    source: SourceId,
    revision: u64,
    filter: u64,
}

impl ViewRevision {
    pub fn new(tab: &SessionState) -> Self {
        Self {
            session: tab.id,
            source: tab.session.source_id,
            revision: tab.session.revision,
            filter: tab.filter.revision,
        }
    }

    pub fn can_append_to(self, tab: &SessionState) -> bool {
        self.session == tab.id
            && self.source == tab.session.source_id
            && tab.session.extends_revision(self.revision)
            && self.filter != tab.filter.revision
            && tab.filter.has_stable_prefix_since(self.filter)
    }
}

/// Retain large view indices across tab switches, never across tab closure.
#[derive(Default)]
pub(crate) struct PanelCache<T> {
    entries: HashMap<SessionId, T>,
    roster: (usize, Option<SessionId>),
}

impl<T: Default> PanelCache<T> {
    pub fn active(&mut self, engine: &WorkspaceEngine) -> &mut T {
        // New tabs are appended with fresh IDs. Checking the tail also catches
        // a close followed by an open between two paints with the same count.
        let roster = (engine.tabs.len(), engine.tabs.last().map(|tab| tab.id));
        if self.roster != roster {
            let open: HashSet<_> = engine.tabs.iter().map(|tab| tab.id).collect();
            self.entries.retain(|id, _| open.contains(id));
            self.roster = roster;
        }
        self.entries.entry(engine.active_tab).or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_inputs::demo;

    #[test]
    fn switching_reuses_panels_and_closing_releases_entries() {
        let session =
            analyzer_inputs::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None)
                .unwrap();
        let (mut engine, _) = WorkspaceEngine::new(vec![
            ("one".into(), None, session.clone()),
            ("two".into(), None, session),
        ]);
        let mut cache = PanelCache::<usize>::default();
        let first = engine.active_tab;
        let second = engine.tabs[1].id;
        *cache.active(&engine) = 42;
        engine.reduce(AppCommand::SwitchTab(second));
        assert_eq!(*cache.active(&engine), 0);
        engine.reduce(AppCommand::SwitchTab(first));
        assert_eq!(*cache.active(&engine), 42);
        engine.reduce(AppCommand::CloseTab(second));
        assert_eq!(*cache.active(&engine), 42);
        assert!(!cache.entries.contains_key(&second));
    }
}
