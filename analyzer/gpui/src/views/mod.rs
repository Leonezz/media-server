pub mod canvas;
pub mod filter_bar;
pub mod frame_list;
pub mod inspector;
pub mod live_bar;
pub mod status_bar;
pub mod timeline;
pub mod top_bar;
pub mod workbench;

pub use canvas::CanvasPanel;
pub use filter_bar::FilterBar;
pub use frame_list::FrameListPanel;
pub use inspector::InspectorPanel;
pub use live_bar::LiveBar;
pub use status_bar::StatusBar;
pub use timeline::TimelinePanel;
pub use top_bar::{TopBar, TopBarEvent};
pub use workbench::AnalyzerWorkbench;
