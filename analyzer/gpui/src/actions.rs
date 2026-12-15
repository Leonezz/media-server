use gpui::{Action, KeyBinding, assets::IconName};

gpui_kit::actions!(
    yams_analyzer,
    [
        ShowOverview,
        ShowTiming,
        ShowBitstream,
        ShowVideo,
        ShowAudio,
        HistoryBack,
        HistoryForward,
        TogglePosition,
        NextPosition,
        ToggleFocus,
        ToggleGuide,
        NextRegion,
        PrevRegion,
        ToggleSingleKeys,
        Preferences,
        NextFrame,
        PrevFrame,
        NextKeyframe,
        PrevKeyframe,
        NextProblem,
        PrevProblem,
        CursorRight,
        CursorLeft,
        NextInspectorRow,
        PrevInspectorRow,
        ToggleFilterMode,
        FocusFilter,
        ToggleLiveBar,
        OpenFile,
        CloseSource,
        ExportSlice,
        ExportReport,
        ClearRecordFilter,
        DismissTransient,
        ClearRange,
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
        GoTo,
        GoToByte,
        Quit,
    ]
);

/// The palette and the workbench share the same actions. Keep display and
/// dispatch metadata together so filtering or reordering a section is safe.
pub(crate) struct PaletteItem {
    pub label: &'static str,
    pub icon: IconName,
    pub keywords: &'static [&'static str],
    pub action: Box<dyn Action>,
}

fn item(
    action: impl Action,
    label: &'static str,
    icon: IconName,
    keywords: &'static [&'static str],
) -> PaletteItem {
    PaletteItem {
        label,
        icon,
        keywords,
        action: Box::new(action),
    }
}

pub(crate) fn palette(single_keys: bool) -> Vec<(&'static str, Vec<PaletteItem>)> {
    let key_label = if single_keys {
        "Disable Single-Key Shortcuts"
    } else {
        "Enable Single-Key Shortcuts"
    };
    vec![
        (
            "Stream & Export",
            vec![
                item(
                    OpenFile,
                    "Open Media File…",
                    IconName::FolderOpen,
                    &["open", "file", "flv", "pcap", "h264"],
                ),
                item(
                    CloseSource,
                    "Close Current Source",
                    IconName::X,
                    &["tab", "close"],
                ),
                item(
                    ToggleLiveBar,
                    "Toggle Live Stream Pull",
                    IconName::Radio,
                    &["live", "rtmp", "rtsp", "http", "stream"],
                ),
                item(
                    ExportSlice,
                    "Export Video or Audio Clip…",
                    IconName::Scissors,
                    &["export", "clip", "range", "slice", "trim"],
                ),
                item(
                    ExportReport,
                    "Export Doctor Report (Markdown / JSON)…",
                    IconName::FileText,
                    &["doctor", "report", "markdown", "json", "export"],
                ),
            ],
        ),
        (
            "Analysis views",
            vec![
                item(ShowOverview, "Overview", IconName::LayoutDashboard, &[]),
                item(ShowTiming, "Timing", IconName::ChartGantt, &[]),
                item(
                    ShowBitstream,
                    "Bitstream · Syntax & Hex",
                    IconName::Binary,
                    &[],
                ),
                item(ShowVideo, "Video", IconName::Film, &[]),
                item(ShowAudio, "Audio", IconName::AudioLines, &[]),
            ],
        ),
        (
            "Navigation & Filter",
            vec![
                item(
                    GoTo,
                    "Go to Record, Time, Byte or Field…",
                    IconName::Search,
                    &["locate", "jump", "seek", "timecode", "goto", "pts"],
                ),
                item(
                    GoToByte,
                    "Go to Byte Offset…",
                    IconName::Binary,
                    &["address", "offset", "hex"],
                ),
                item(
                    FocusFilter,
                    "Focus Filter Input",
                    IconName::Search,
                    &["filter", "search", "query"],
                ),
                item(
                    ToggleFilterMode,
                    "Toggle Filter / Highlight Mode",
                    IconName::Funnel,
                    &["filter", "highlight", "dim", "hide"],
                ),
                item(
                    ClearRecordFilter,
                    "Clear Record Filters",
                    IconName::Funnel,
                    &["hidden", "show all", "tracks"],
                ),
                item(
                    NextKeyframe,
                    "Next Keyframe",
                    IconName::ChevronRight,
                    &["next", "keyframe", "idr"],
                ),
                item(
                    PrevKeyframe,
                    "Previous Keyframe",
                    IconName::ChevronLeft,
                    &["prev", "previous", "keyframe", "idr"],
                ),
                item(
                    NextProblem,
                    "Next Diagnostic Problem",
                    IconName::Activity,
                    &["problem", "issue", "error", "warning"],
                ),
                item(
                    PrevProblem,
                    "Previous Diagnostic Problem",
                    IconName::Activity,
                    &["problem", "issue", "error", "warning"],
                ),
                item(HistoryBack, "Back", IconName::ChevronLeft, &["history"]),
                item(
                    HistoryForward,
                    "Forward",
                    IconName::ChevronRight,
                    &["history"],
                ),
                item(
                    TogglePosition,
                    "Mark / Unmark Position",
                    IconName::Bookmark,
                    &[],
                ),
                item(
                    NextPosition,
                    "Go to Next Marked Position",
                    IconName::BookmarkCheck,
                    &[],
                ),
                item(
                    ClearSelection,
                    "Clear Field and Byte Selection",
                    IconName::X,
                    &["syntax", "hex"],
                ),
                item(
                    ClearRange,
                    "Clear Timeline Range",
                    IconName::X,
                    &["clear", "range", "export"],
                ),
            ],
        ),
        (
            "Video",
            vec![
                item(
                    SelectChannelRgb,
                    "RGB Preview",
                    IconName::Film,
                    &["video", "channel"],
                ),
                item(
                    SelectChannelY,
                    "Luma · Y",
                    IconName::Film,
                    &["video", "channel"],
                ),
                item(
                    SelectChannelU,
                    "Chroma · U",
                    IconName::Film,
                    &["video", "channel", "cb"],
                ),
                item(
                    SelectChannelV,
                    "Chroma · V",
                    IconName::Film,
                    &["video", "channel", "cr"],
                ),
                item(
                    ToggleHistogram,
                    "Toggle Video Histogram",
                    IconName::ChartColumn,
                    &["histogram", "luma", "video"],
                ),
                item(
                    ResetZoom,
                    "Reset Canvas Zoom",
                    IconName::RefreshCw,
                    &["zoom", "reset", "100%"],
                ),
            ],
        ),
        (
            "Layout & Keyboard",
            vec![
                item(
                    Preferences,
                    "Appearance & Layout…",
                    IconName::Settings,
                    &[
                        "density", "layout", "accent", "theme", "contrast", "motion", "keyboard",
                    ],
                ),
                item(
                    ToggleGuide,
                    "Toggle Context Guide",
                    IconName::BookOpen,
                    &["help", "explain", "learn", "field"],
                ),
                item(ToggleFocus, "Toggle Focus", IconName::Maximize, &[]),
                item(
                    ToggleSingleKeys,
                    key_label,
                    IconName::Keyboard,
                    &["accessibility", "keyboard", "shortcuts"],
                ),
            ],
        ),
    ]
}

const SINGLE_KEYS: &str = "AnalyzerWorkbench && editing == false && shortcuts == true";
pub fn build_keybindings() -> Vec<KeyBinding> {
    let nav_ctx = Some("AnalyzerWorkbench && editing == false");
    let single_ctx = Some(SINGLE_KEYS);
    let global_ctx = Some("AnalyzerWorkbench");

    vec![
        // Always-available Cmd shortcuts & Escape
        KeyBinding::new("cmd-,", Preferences, nav_ctx),
        KeyBinding::new("f1", ToggleGuide, nav_ctx),
        KeyBinding::new("cmd-o", OpenFile, global_ctx),
        KeyBinding::new("cmd-w", CloseSource, global_ctx),
        KeyBinding::new("cmd-g", GoTo, nav_ctx),
        KeyBinding::new("g", GoTo, single_ctx),
        KeyBinding::new("j", GoToByte, single_ctx),
        KeyBinding::new("cmd-k", OpenCommandPalette, global_ctx),
        KeyBinding::new("cmd-l", ToggleLiveBar, global_ctx),
        KeyBinding::new("cmd-f", FocusFilter, global_ctx),
        KeyBinding::new("cmd-e", ExportSlice, global_ctx),
        KeyBinding::new("cmd-shift-e", ExportReport, global_ctx),
        KeyBinding::new("escape", DismissTransient, global_ctx),
        KeyBinding::new("cmd-q", Quit, None),
        // Single-key & arrow shortcuts disabled while typing inside Filter/Live URL input
        KeyBinding::new("right", CursorRight, nav_ctx),
        KeyBinding::new("left", CursorLeft, nav_ctx),
        KeyBinding::new("shift-right", NextKeyframe, nav_ctx),
        KeyBinding::new("shift-left", PrevKeyframe, nav_ctx),
        KeyBinding::new("]", NextFrame, single_ctx),
        KeyBinding::new("[", PrevFrame, single_ctx),
        KeyBinding::new("shift-]", NextProblem, single_ctx),
        KeyBinding::new("shift-[", PrevProblem, single_ctx),
        KeyBinding::new("alt-left", HistoryBack, nav_ctx),
        KeyBinding::new("alt-right", HistoryForward, nav_ctx),
        KeyBinding::new("m", TogglePosition, single_ctx),
        KeyBinding::new("shift-m", NextPosition, single_ctx),
        KeyBinding::new("f6", NextRegion, nav_ctx),
        KeyBinding::new("shift-f6", PrevRegion, nav_ctx),
        KeyBinding::new("down", NextInspectorRow, nav_ctx),
        KeyBinding::new("up", PrevInspectorRow, nav_ctx),
        KeyBinding::new("alt-f", ToggleFilterMode, nav_ctx),
        KeyBinding::new("f", ToggleFocus, single_ctx),
        KeyBinding::new("/", OpenCommandPalette, single_ctx),
        KeyBinding::new("=", ZoomIn, single_ctx),
        KeyBinding::new("-", ZoomOut, single_ctx),
        KeyBinding::new("0", ResetZoom, single_ctx),
        KeyBinding::new("1", ShowOverview, single_ctx),
        KeyBinding::new("2", ShowTiming, single_ctx),
        KeyBinding::new("3", ShowBitstream, single_ctx),
        KeyBinding::new("4", ShowVideo, single_ctx),
        KeyBinding::new("5", ShowAudio, single_ctx),
        KeyBinding::new("alt-1", SelectChannelRgb, nav_ctx),
        KeyBinding::new("alt-2", SelectChannelY, nav_ctx),
        KeyBinding::new("alt-3", SelectChannelU, nav_ctx),
        KeyBinding::new("alt-4", SelectChannelV, nav_ctx),
        KeyBinding::new("h", ToggleHistogram, single_ctx),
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
    fn commands_do_not_write_export_endpoints_or_clear_fields_on_escape() {
        let bindings = build_keybindings();
        let has = |action: &dyn Action| bindings.iter().any(|key| key.action().partial_eq(action));
        assert!(has(&DismissTransient));
        assert!(!has(&ClearSelection));
        assert!(!has(&ClearRange));
        assert!(has(&GoTo) && has(&GoToByte));
        assert!(has(&TogglePosition) && has(&NextPosition));
        assert!(has(&ToggleGuide));

        for enabled in [true, false] {
            let actions = palette(enabled)
                .into_iter()
                .flat_map(|(_, items)| items.into_iter().map(|item| item.action))
                .collect::<Vec<_>>();
            for (index, action) in actions.iter().enumerate() {
                assert!(
                    !actions[..index]
                        .iter()
                        .any(|other| other.partial_eq(action.as_ref())),
                    "duplicate command {}",
                    action.name()
                );
            }
            assert!(
                actions
                    .iter()
                    .any(|action| action.partial_eq(&ClearSelection))
            );
            assert!(
                actions
                    .iter()
                    .any(|action| action.partial_eq(&ToggleSingleKeys))
            );
        }
    }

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
        let single = KeyBindingContextPredicate::parse(SINGLE_KEYS).unwrap();
        let accepts = |s| single.eval(&[KeyContext::parse(s).unwrap()]);
        assert!(accepts("AnalyzerWorkbench editing=false shortcuts=true"));
        assert!(!accepts("AnalyzerWorkbench editing=false shortcuts=false"));
        assert!(!accepts("AnalyzerWorkbench editing=true shortcuts=true"));
    }
}
