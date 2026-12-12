use gpui::KeyBinding;

gpui_kit::actions!(
    yams_analyzer,
    [
        NextFrame,
        PrevFrame,
        NextKeyframe,
        PrevKeyframe,
        NextProblem,
        PrevProblem,
        NextInspectorRow,
        PrevInspectorRow,
        ToggleReviewMode,
        ToggleFilterMode,
        FocusFilter,
        ToggleLiveBar,
        OpenFile,
        ExportSlice,
        ExportReport,
        MarkIn,
        MarkOut,
        ClearMarks,
        ZoomIn,
        ZoomOut,
        ResetZoom,
        SelectChannelRgb,
        SelectChannelY,
        SelectChannelU,
        SelectChannelV,
        ToggleHistogram,
        ClearSelection,
        OpenCommandPalette,
        Quit,
    ]
);

pub fn build_keybindings() -> Vec<KeyBinding> {
    let nav_ctx = Some("AnalyzerWorkbench && editing == false");
    let global_ctx = Some("AnalyzerWorkbench");

    vec![
        // Always-available Cmd shortcuts & Escape
        KeyBinding::new("cmd-o", OpenFile, global_ctx),
        KeyBinding::new("cmd-k", OpenCommandPalette, global_ctx),
        KeyBinding::new("cmd-l", ToggleLiveBar, global_ctx),
        KeyBinding::new("cmd-f", FocusFilter, global_ctx),
        KeyBinding::new("cmd-e", ExportSlice, global_ctx),
        KeyBinding::new("cmd-shift-e", ExportReport, global_ctx),
        KeyBinding::new("escape", ClearSelection, global_ctx),
        KeyBinding::new("cmd-q", Quit, None),
        // Single-key & arrow shortcuts disabled while typing inside Filter/Live URL input
        KeyBinding::new("right", NextFrame, nav_ctx),
        KeyBinding::new("left", PrevFrame, nav_ctx),
        KeyBinding::new("shift-right", NextKeyframe, nav_ctx),
        KeyBinding::new("shift-left", PrevKeyframe, nav_ctx),
        KeyBinding::new("]", NextProblem, nav_ctx),
        KeyBinding::new("[", PrevProblem, nav_ctx),
        KeyBinding::new("down", NextInspectorRow, nav_ctx),
        KeyBinding::new("up", PrevInspectorRow, nav_ctx),
        KeyBinding::new("tab", ToggleReviewMode, nav_ctx),
        KeyBinding::new("f", ToggleFilterMode, nav_ctx),
        KeyBinding::new("/", FocusFilter, nav_ctx),
        KeyBinding::new("i", MarkIn, nav_ctx),
        KeyBinding::new("o", MarkOut, nav_ctx),
        KeyBinding::new("shift-x", ClearMarks, nav_ctx),
        KeyBinding::new("=", ZoomIn, nav_ctx),
        KeyBinding::new("-", ZoomOut, nav_ctx),
        KeyBinding::new("0", ResetZoom, nav_ctx),
        KeyBinding::new("1", SelectChannelRgb, nav_ctx),
        KeyBinding::new("2", SelectChannelY, nav_ctx),
        KeyBinding::new("3", SelectChannelU, nav_ctx),
        KeyBinding::new("4", SelectChannelV, nav_ctx),
        KeyBinding::new("h", ToggleHistogram, nav_ctx),
    ]
}

pub fn register_keybindings(cx: &mut gpui::App) {
    cx.bind_keys(build_keybindings());
}

#[cfg(test)]
mod tests {
    use gpui::{KeyBindingContextPredicate, KeyContext};

    use super::*;

    #[test]
    fn test_keybindings_and_contexts_parse() {
        let bindings = build_keybindings();
        assert!(!bindings.is_empty());

        let pred = KeyBindingContextPredicate::parse("AnalyzerWorkbench && editing == false")
            .expect("nav predicate parses");
        let nav_ready = [KeyContext::parse("AnalyzerWorkbench editing=false").unwrap()];
        let editing = [KeyContext::parse("AnalyzerWorkbench editing=true").unwrap()];
        assert!(pred.eval(&nav_ready));
        assert!(!pred.eval(&editing));
    }
}
