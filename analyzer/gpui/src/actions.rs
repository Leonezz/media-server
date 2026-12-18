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
        "关闭单键快捷操作"
    } else {
        "开启单键快捷操作"
    };
    vec![
        (
            "来源与导出",
            vec![
                item(
                    OpenFile,
                    "打开媒体文件…",
                    IconName::FolderOpen,
                    &[
                        "open", "file", "flv", "mp4", "fmp4", "m4s", "cmaf", "m3u8", "mpd", "hls",
                        "dash", "pcap", "h264",
                    ],
                ),
                item(CloseSource, "关闭当前来源", IconName::X, &["tab", "close"]),
                item(
                    ToggleLiveBar,
                    "展开或收起直播栏",
                    IconName::Radio,
                    &["live", "rtmp", "rtsp", "http", "stream"],
                ),
                item(
                    ExportSlice,
                    "导出媒体范围…",
                    IconName::Scissors,
                    &["export", "clip", "range", "slice", "trim"],
                ),
                item(
                    ExportReport,
                    "导出分析报告 · Markdown / JSON…",
                    IconName::FileText,
                    &["doctor", "report", "markdown", "json", "export"],
                ),
            ],
        ),
        (
            "分析视图",
            vec![
                item(ShowOverview, "概览", IconName::LayoutDashboard, &[]),
                item(ShowTiming, "时序", IconName::ChartGantt, &[]),
                item(ShowBitstream, "码流 · 语法树与 Hex", IconName::Binary, &[]),
                item(ShowVideo, "视频", IconName::Film, &[]),
                item(ShowAudio, "音频", IconName::AudioLines, &[]),
            ],
        ),
        (
            "定位与筛选",
            vec![
                item(
                    GoTo,
                    "定位到记录、时间、字节或字段…",
                    IconName::Search,
                    &["locate", "jump", "seek", "timecode", "goto", "pts"],
                ),
                item(
                    GoToByte,
                    "定位到字节偏移…",
                    IconName::Binary,
                    &["address", "offset", "hex"],
                ),
                item(
                    FocusFilter,
                    "筛选记录",
                    IconName::Search,
                    &["filter", "search", "query"],
                ),
                item(
                    ToggleFilterMode,
                    "切换筛选或高亮",
                    IconName::Funnel,
                    &["filter", "highlight", "dim", "hide"],
                ),
                item(
                    ClearRecordFilter,
                    "清除记录筛选",
                    IconName::Funnel,
                    &["hidden", "show all", "tracks"],
                ),
                item(
                    NextKeyframe,
                    "下一关键帧",
                    IconName::ChevronRight,
                    &["next", "keyframe", "idr"],
                ),
                item(
                    PrevKeyframe,
                    "上一关键帧",
                    IconName::ChevronLeft,
                    &["prev", "previous", "keyframe", "idr"],
                ),
                item(
                    NextProblem,
                    "下一个问题",
                    IconName::Activity,
                    &["problem", "issue", "error", "warning"],
                ),
                item(
                    PrevProblem,
                    "上一个问题",
                    IconName::Activity,
                    &["problem", "issue", "error", "warning"],
                ),
                item(HistoryBack, "后退", IconName::ChevronLeft, &["history"]),
                item(HistoryForward, "前进", IconName::ChevronRight, &["history"]),
                item(
                    TogglePosition,
                    "标记或移除当前位置",
                    IconName::Bookmark,
                    &[],
                ),
                item(NextPosition, "下一个标记", IconName::BookmarkCheck, &[]),
                item(
                    ClearSelection,
                    "清除字段和字节选择",
                    IconName::X,
                    &["syntax", "hex"],
                ),
                item(
                    ClearRange,
                    "清除时间轴选区",
                    IconName::X,
                    &["clear", "range", "export"],
                ),
            ],
        ),
        (
            "视频",
            vec![
                item(
                    SelectChannelRgb,
                    "RGB 预览",
                    IconName::Film,
                    &["video", "channel"],
                ),
                item(
                    SelectChannelY,
                    "亮度 · Y",
                    IconName::Film,
                    &["video", "channel"],
                ),
                item(
                    SelectChannelU,
                    "色度 · U",
                    IconName::Film,
                    &["video", "channel", "cb"],
                ),
                item(
                    SelectChannelV,
                    "色度 · V",
                    IconName::Film,
                    &["video", "channel", "cr"],
                ),
                item(
                    ToggleHistogram,
                    "显示或隐藏亮度直方图",
                    IconName::ChartColumn,
                    &["histogram", "luma", "video"],
                ),
                item(
                    ResetZoom,
                    "恢复画布缩放",
                    IconName::RefreshCw,
                    &["zoom", "reset", "100%"],
                ),
            ],
        ),
        (
            "应用与偏好设置",
            vec![
                item(
                    KeyboardHelp,
                    "快捷键与区域导航",
                    IconName::Keyboard,
                    &["keyboard", "shortcuts", "help"],
                ),
                item(
                    Preferences,
                    "外观与布局…",
                    IconName::Settings,
                    &[
                        "density", "layout", "accent", "theme", "contrast", "motion", "keyboard",
                    ],
                ),
                item(
                    ShowSystemStatus,
                    "进程资源与软件更新…",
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
                    "开始或停止性能录制",
                    IconName::Activity,
                    &["profiler", "diagnostics", "fxprof", "tracing", "性能"],
                ),
                item(
                    ToggleGuide,
                    "显示或隐藏上下文讲解",
                    IconName::BookOpen,
                    &["help", "explain", "learn", "field"],
                ),
                item(ToggleFocus, "切换专注视图", IconName::Maximize, &[]),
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
