use gpui::KeyBinding;

gpui::actions!(
    yams_analyzer,
    [
        NextFrame,
        PrevFrame,
        NextKeyframe,
        PrevKeyframe,
        NextProblem,
        PrevProblem,
        ToggleReviewMode,
        ToggleFilterMode,
        SelectChannelRgb,
        SelectChannelY,
        SelectChannelU,
        SelectChannelV,
        ToggleHistogram,
        ClearSelection,
        Quit,
    ]
);

pub fn register_keybindings(cx: &mut gpui::App) {
    cx.bind_keys([
        KeyBinding::new("right", NextFrame, None),
        KeyBinding::new("left", PrevFrame, None),
        KeyBinding::new("shift-right", NextKeyframe, None),
        KeyBinding::new("shift-left", PrevKeyframe, None),
        KeyBinding::new("]", NextProblem, None),
        KeyBinding::new("[", PrevProblem, None),
        KeyBinding::new("tab", ToggleReviewMode, None),
        KeyBinding::new("f", ToggleFilterMode, None),
        KeyBinding::new("1", SelectChannelRgb, None),
        KeyBinding::new("2", SelectChannelY, None),
        KeyBinding::new("3", SelectChannelU, None),
        KeyBinding::new("4", SelectChannelV, None),
        KeyBinding::new("h", ToggleHistogram, None),
        KeyBinding::new("escape", ClearSelection, None),
        KeyBinding::new("cmd-q", Quit, None),
    ]);
}
