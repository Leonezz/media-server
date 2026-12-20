//! Exercise the process-wide preference in its own test executable, so the
//! language cannot change under unrelated projection tests.
use std::sync::Arc;

rust_i18n::i18n!("resources", fallback = "en");

use analyzer_app::{
    AnalysisView, AppCommand, FilterPreset, StageDataKind, WorkspaceEngine,
    messages::{Notice, analyzer_error},
};
use analyzer_inputs::{EntityAnchor, TransportId, demo};

#[test]
fn switching_language_preserves_selection_bytes_bookmarks_and_decode_generation() {
    let original = rust_i18n::locale();
    rust_i18n::set_locale("en");
    let source = demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap();
    let (mut engine, _) = WorkspaceEngine::new(vec![("例子.flv".into(), None, source)]);
    engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Bitstream));
    engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Transport(
        TransportId(0),
    )));
    engine.reduce(AppCommand::SelectByteOffset(1));
    engine.reduce(AppCommand::TogglePositionMark);
    engine.set_status(
        Notice::new(|locale| {
            analyzer_error(&analyzer_core::AnalyzerError::EmptyInput("FLV"), locale)
        }),
        true,
    );
    let tab = engine.active_tab();
    let position = tab.current_position();
    let generation = tab.decode_gen;
    let view = tab.inspect_view.clone().expect("transport syntax");
    let source = tab.session.clone();
    let filter = FilterPreset::Keyframes.label();

    for (language, name, section, status) in [
        ("en", "Bitstream", "Transport", "Empty FLV input"),
        ("zh-CN", "码流", "传输层", "FLV 输入为空"),
        ("en", "Bitstream", "Transport", "Empty FLV input"),
    ] {
        rust_i18n::set_locale(language);
        engine.active_tab_mut().refresh_stage_data();
        let tab = engine.active_tab();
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
    let mp3_reason = analyzer_core::TrackCapabilityReason::UnsupportedEsdsObjectType {
        object_type_indication: 0x6B,
    };
    let handler_reason = analyzer_core::TrackCapabilityReason::UnknownHandler {
        handler: "meta".to_owned(),
    };
    let preview_reason = analyzer_core::TrackCapabilityReason::NoPreviewDecoder {
        codec: analyzer_inputs::codecs::VP9,
    };
    for (language, unknown_label, oti_text, handler_text, preview_text) in [
        (
            "en",
            "Unknown track",
            "Unsupported esds OTI 0x6B",
            "Unsupported handler meta",
            "No preview decoder for VP9",
        ),
        (
            "zh-CN",
            "未知轨道",
            "不支持的 esds OTI 0x6B",
            "不支持的处理器 meta",
            "暂无 VP9 预览解码器",
        ),
    ] {
        rust_i18n::set_locale(language);
        assert_eq!(rust_i18n::t!("overview_unknown_track"), unknown_label);
        assert_eq!(
            analyzer_app::format_track_capability_reason(&mp3_reason),
            oti_text
        );
        assert_eq!(
            analyzer_app::format_track_capability_reason(&handler_reason),
            handler_text
        );
        assert_eq!(
            analyzer_app::format_track_capability_reason(&preview_reason),
            preview_text
        );
    }
    rust_i18n::set_locale(&original);
}
