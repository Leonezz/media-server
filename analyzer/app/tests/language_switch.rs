//! Exercise the process-wide preference in its own test executable, so the
//! language cannot change under unrelated projection tests.
use std::sync::Arc;

use analyzer_app::{
    AnalysisView, AppCommand, FilterPreset, StageDataKind, WorkspaceEngine,
    messages::{Language, Notice},
    tr,
};
use analyzer_core::{EntityAnchor, TransportId, demo};

#[test]
fn switching_language_preserves_selection_bytes_bookmarks_and_decode_generation() {
    let original = Language::current();
    Language::English.select();
    let source = demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap();
    let (mut engine, _) = WorkspaceEngine::new(vec![("例子.flv".into(), None, source)]);
    engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Bitstream));
    engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Transport(
        TransportId(0),
    )));
    engine.reduce(AppCommand::SelectByteOffset(1));
    engine.reduce(AppCommand::TogglePositionMark);
    engine.set_status(Notice::new(|language| language.capture_status(&403)), true);
    let tab = engine.active_tab();
    let position = tab.current_position();
    let generation = tab.decode_gen;
    let view = tab.inspect_view.clone().expect("transport syntax");
    let source = tab.session.clone();
    let filter = FilterPreset::Keyframes.label();

    for (language, name, section, status) in [
        (
            Language::English,
            "Bitstream",
            "Transport",
            "Server returned HTTP 403",
        ),
        (
            Language::SimplifiedChinese,
            "码流",
            "传输层",
            "服务器返回 HTTP 403",
        ),
        (
            Language::English,
            "Bitstream",
            "Transport",
            "Server returned HTTP 403",
        ),
    ] {
        language.select();
        engine.active_tab_mut().refresh_stage_data();
        let tab = engine.active_tab();
        assert_eq!(tr!(workspace_bitstream), name);
        assert_eq!(tab.analysis_view.label(), name);
        assert_eq!(tab.title, "例子.flv");
        assert_eq!(engine.status_message.as_ref().unwrap().0.current(), status);
        let StageDataKind::Transport { sections, .. } = &tab.stage_data else {
            panic!("lost transport selection");
        };
        assert_eq!(sections[0].title, section);
        assert_eq!(tab.current_position(), position);
        assert_eq!(tab.position_marks().next(), Some(&position));
        assert_eq!(tab.decode_gen, generation);
        assert_eq!(FilterPreset::Keyframes.label(), filter);
        assert!(Arc::ptr_eq(&view, tab.inspect_view.as_ref().unwrap()));
        assert!(Arc::ptr_eq(&source, &tab.session));
    }
    original.select();
}
