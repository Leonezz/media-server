use analyzer_app::tr;
use gpui::{Action, KeyBinding, assets::IconName};

#[cfg(feature = "diagnostics")]
gpui_kit::actions!(yams_analyzer, [ToggleProfiler]);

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
        KeyboardHelp,
        NextRegion,
        PrevRegion,
        ToggleSingleKeys,
        Preferences,
        ShowSystemStatus,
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
        tr!(action_disable_single)
    } else {
        tr!(action_enable_single)
    };
    vec![
        (
            tr!(action_sources),
            vec![
                item(
                    OpenFile,
                    tr!(action_open),
                    IconName::FolderOpen,
                    &[
                        "open", "file", "flv", "mp4", "fmp4", "m4s", "cmaf", "m3u8", "mpd", "hls",
                        "dash", "pcap", "h264",
                    ],
                ),
                item(
                    CloseSource,
                    tr!(action_close),
                    IconName::X,
                    &["tab", "close"],
                ),
                item(
                    ToggleLiveBar,
                    tr!(action_live),
                    IconName::Radio,
                    &["live", "rtmp", "rtsp", "http", "stream"],
                ),
                item(
                    ExportSlice,
                    tr!(action_export),
                    IconName::Scissors,
                    &["export", "clip", "range", "slice", "trim"],
                ),
                item(
                    ExportReport,
                    tr!(action_report),
                    IconName::FileText,
                    &["doctor", "report", "markdown", "json", "export"],
                ),
            ],
        ),
        (
            tr!(action_views),
            vec![
                item(
                    ShowOverview,
                    tr!(action_overview),
                    IconName::LayoutDashboard,
                    &[],
                ),
                item(ShowTiming, tr!(action_timing), IconName::ChartGantt, &[]),
                item(ShowBitstream, tr!(action_syntax), IconName::Binary, &[]),
                item(ShowVideo, tr!(action_video), IconName::Film, &[]),
                item(ShowAudio, tr!(action_audio), IconName::AudioLines, &[]),
            ],
        ),
        (
            tr!(action_navigate),
            vec![
                item(
                    GoTo,
                    tr!(action_locate),
                    IconName::Search,
                    &["locate", "jump", "seek", "timecode", "goto", "pts"],
                ),
                item(
                    GoToByte,
                    tr!(action_offset),
                    IconName::Binary,
                    &["address", "offset", "hex"],
                ),
                item(
                    FocusFilter,
                    tr!(action_filter),
                    IconName::Search,
                    &["filter", "search", "query"],
                ),
                item(
                    ToggleFilterMode,
                    tr!(action_filter_mode),
                    IconName::Funnel,
                    &["filter", "highlight", "dim", "hide"],
                ),
                item(
                    ClearRecordFilter,
                    tr!(action_clear_filter),
                    IconName::Funnel,
                    &["hidden", "show all", "tracks"],
                ),
                item(
                    NextKeyframe,
                    tr!(action_next_key),
                    IconName::ChevronRight,
                    &["next", "keyframe", "idr"],
                ),
                item(
                    PrevKeyframe,
                    tr!(action_prev_key),
                    IconName::ChevronLeft,
                    &["prev", "previous", "keyframe", "idr"],
                ),
                item(
                    NextProblem,
                    tr!(action_next_issue),
                    IconName::Activity,
                    &["problem", "issue", "error", "warning"],
                ),
                item(
                    PrevProblem,
                    tr!(action_prev_issue),
                    IconName::Activity,
                    &["problem", "issue", "error", "warning"],
                ),
                item(
                    HistoryBack,
                    tr!(action_back),
                    IconName::ChevronLeft,
                    &["history"],
                ),
                item(
                    HistoryForward,
                    tr!(action_forward),
                    IconName::ChevronRight,
                    &["history"],
                ),
                item(TogglePosition, tr!(action_mark), IconName::Bookmark, &[]),
                item(
                    NextPosition,
                    tr!(action_next_mark),
                    IconName::BookmarkCheck,
                    &[],
                ),
                item(
                    ClearSelection,
                    tr!(action_clear_field),
                    IconName::X,
                    &["syntax", "hex"],
                ),
                item(
                    ClearRange,
                    tr!(action_clear_range),
                    IconName::X,
                    &["clear", "range", "export"],
                ),
            ],
        ),
        (
            tr!(action_video),
            vec![
                item(
                    SelectChannelRgb,
                    tr!(action_rgb),
                    IconName::Film,
                    &["video", "channel"],
                ),
                item(
                    SelectChannelY,
                    tr!(action_luma),
                    IconName::Film,
                    &["video", "channel"],
                ),
                item(
                    SelectChannelU,
                    tr!(action_u),
                    IconName::Film,
                    &["video", "channel", "cb"],
                ),
                item(
                    SelectChannelV,
                    tr!(action_v),
                    IconName::Film,
                    &["video", "channel", "cr"],
                ),
                item(
                    ToggleHistogram,
                    tr!(action_histogram),
                    IconName::ChartColumn,
                    &["histogram", "luma", "video"],
                ),
                item(
                    ResetZoom,
                    tr!(action_reset_zoom),
                    IconName::RefreshCw,
                    &["zoom", "reset", "100%"],
                ),
            ],
        ),
        (
            tr!(action_preferences),
            vec![
                item(
                    KeyboardHelp,
                    tr!(action_shortcuts),
                    IconName::Keyboard,
                    &["keyboard", "shortcuts", "help"],
                ),
                item(
                    Preferences,
                    tr!(action_appearance),
                    IconName::Settings,
                    &[
                        "language", "locale", "i18n", "语言", "中文", "English", "density",
                        "layout", "accent", "theme", "contrast", "motion", "keyboard",
                    ],
                ),
                item(
                    ShowSystemStatus,
                    tr!(action_system),
                    IconName::Activity,
                    &[
                        "CPU",
                        "GPU",
                        "内存",
                        "关于",
                        "版本",
                        "检查更新",
                        "about",
                        "update",
                        "OTA",
                    ],
                ),
                #[cfg(feature = "diagnostics")]
                item(
                    ToggleProfiler,
                    tr!(action_profile),
                    IconName::Activity,
                    &["profiler", "diagnostics", "fxprof", "tracing", "性能"],
                ),
                item(
                    ToggleGuide,
                    tr!(action_guide),
                    IconName::BookOpen,
                    &["help", "explain", "learn", "field"],
                ),
                item(ToggleFocus, tr!(action_focus), IconName::Maximize, &[]),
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
        KeyBinding::new("shift-/", KeyboardHelp, single_ctx),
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
        #[cfg(feature = "diagnostics")]
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-shift-p"
            } else {
                "ctrl-shift-p"
            },
            ToggleProfiler,
            None,
        ),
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
