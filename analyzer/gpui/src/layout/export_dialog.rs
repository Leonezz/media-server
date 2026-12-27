use std::borrow::Cow;
use std::{cell::Cell, num::ParseIntError, sync::Arc};

use analyzer_app::SessionState;
use analyzer_core::{
    AnalysisSession, AnalyzerError, ExportCapability, ExportPlan, ExportRange, ExportRequest,
    ExportTracks, MediaTrack, TrackKind, export::ExportTarget,
};
use gpui::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement,
    Render, StatefulInteractiveElement as _, Styled, Subscription, Window, div, px,
};
use gpui_kit::component::{
    Disableable as _, Sizable as _, WindowExt as _,
    input::{Input, InputEvent, InputState},
};
use rust_i18n::t;

use crate::{
    components::{action, bytes, choice, primary, readout, tool},
    design::{colors, metrics},
};

pub(crate) fn available(tab: &SessionState) -> bool {
    !tab.session.frames.is_empty()
        && tab.session.export_capability() != ExportCapability::Unavailable
}

#[derive(Clone, Copy)]
struct Presets {
    all: (usize, usize),
    selected: Option<(usize, usize)>,
    marked: Option<(usize, usize)>,
}

impl Presets {
    fn new(tab: &SessionState) -> Self {
        let selected = tab.inspected_frame().and_then(|id| tab.session.frame(id));
        Self {
            all: (0, tab.session.frames.len().saturating_sub(1)),
            selected: selected.map(|frame| (frame.index, frame.index)),
            marked: tab.frame_range(),
        }
    }

    fn initial(self) -> (usize, usize) {
        self.marked.or(self.selected).unwrap_or(self.all)
    }
}

#[derive(Debug, Clone, Copy)]
enum RecordField {
    First,
    Last,
}

impl RecordField {
    fn label(self) -> Cow<'static, str> {
        match self {
            Self::First => t!("first_record"),
            Self::Last => t!("last_record"),
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum PreviewError {
    #[error("No media records are available for export")]
    Empty,
    #[error("{0:?} record number is required")]
    Missing(RecordField),
    #[error("{0:?} record number must be a nonnegative integer with an optional # prefix")]
    Invalid(RecordField),
    #[error("{name:?} record number must be between 0 and {max}")]
    Overflow {
        name: RecordField,
        max: usize,
        #[source]
        source: ParseIntError,
    },
    #[error("{name:?} record number must be between 0 and {max}")]
    Outside {
        name: RecordField,
        max: usize,
        value: usize,
    },
    #[error("The last record must not precede the first")]
    Reversed { start: usize, end: usize },
    #[error("{0}")]
    Plan(#[from] AnalyzerError),
}

impl PreviewError {
    fn user_message(&self) -> String {
        match self {
            Self::Empty => t!("preview_empty").into_owned(),
            Self::Missing(field) => t!("preview_missing", field = field.label()).into_owned(),
            Self::Invalid(field) => t!("preview_invalid", field = field.label()).into_owned(),
            Self::Overflow { name, max, .. } | Self::Outside { name, max, .. } => {
                t!("preview_range", field = name.label(), max = max).into_owned()
            }
            Self::Reversed { .. } => t!("preview_reversed").into_owned(),
            Self::Plan(error) => {
                analyzer_app::messages::analyzer_error(error, &rust_i18n::locale())
            }
        }
    }
}

fn preview(
    session: &AnalysisSession,
    first: &str,
    last: &str,
    align: bool,
    selected_tracks: Option<ExportTracks>,
) -> Result<ExportPlan, PreviewError> {
    let Some(max) = session.frames.len().checked_sub(1) else {
        return Err(PreviewError::Empty);
    };
    let parse = |name: RecordField, text: &str| {
        let text = text.trim();
        let digits = text.strip_prefix('#').unwrap_or(text);
        if digits.is_empty() {
            return Err(PreviewError::Missing(name));
        }
        if !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(PreviewError::Invalid(name));
        }
        let value = digits
            .parse::<usize>()
            .map_err(|source| PreviewError::Overflow { name, max, source })?;
        if value > max {
            return Err(PreviewError::Outside { name, max, value });
        }
        Ok(value)
    };
    let start = parse(RecordField::First, first)?;
    let end = parse(RecordField::Last, last)?;
    if start > end {
        return Err(PreviewError::Reversed { start, end });
    }
    session
        .export_plan(ExportRequest {
            target: selected_tracks.map_or(ExportTarget::Source, ExportTarget::Mp4),
            range: ExportRange {
                start_frame: start,
                end_frame: end,
                snap_to_gop_idr: align,
            },
        })
        .map_err(PreviewError::Plan)
}

fn source_hint(tab: &SessionState) -> String {
    let session = &tab.session;
    let format = session.format.short_label();
    let source = match session.export_capability() {
        ExportCapability::Reconstructed => t!("export_flv"),
        ExportCapability::Remux => t!("export_mp4"),
        ExportCapability::Original => t!("export_original"),
        ExportCapability::Unavailable => t!("export_report_only"),
    };
    let scope = if tab.coverage.is_some() {
        t!("export_indexed")
    } else if tab.live.is_live {
        t!("export_snapshot")
    } else {
        "".into()
    };
    let layer = if session
        .wire_stream(analyzer_core::WireDirection::Rx)
        .is_some()
    {
        t!("export_strip")
    } else {
        "".into()
    };
    format!("{format} · {source}{layer}{scope}")
}

fn range_label(first: usize, last: usize) -> String {
    if first == last {
        t!("export_one", record = first).into_owned()
    } else {
        t!(
            "export_range",
            first = first,
            last = last,
            count = last - first + 1
        )
        .into_owned()
    }
}

fn plan_warnings(session: &AnalysisSession, plan: &ExportPlan) -> Vec<String> {
    let mut warnings = vec![];
    if let Some(first) = plan.first_damaged {
        warnings.push(
            t!(
                "export_damaged",
                record = first.0,
                count = plan.damaged_records
            )
            .into_owned(),
        );
    }
    if let Some(first) = plan.first_picture.and_then(|id| session.frame(id))
        && first.kind == analyzer_core::FrameKind::VideoDelta
    {
        warnings.push(t!("export_dependent", frame = first.id.0).into_owned());
    }
    warnings
}

/// The session number is the selection key. A source ID can recur in a later moov.
fn track_label(track: &MediaTrack) -> String {
    let mut label = format!("#{} {}", track.id.0, track.codec.short_name());
    if let (Some(source), Some(init)) = (track.source_track_id, track.init_packet) {
        label.push_str(&format!(" · MP4 ID {source} · moov #{}", init.0));
    }
    label
}

fn plan_details(session: &AnalysisSession, plan: ExportPlan) -> gpui::Div {
    let start = plan.output.start_frame;
    let end = plan.output.end_frame;
    let requested = plan.requested_start;
    let mut configs = match plan.config_count {
        0 => t!("stage_none").into_owned(),
        n if plan.configurations().is_empty() => t!("export_configs", count = n).into_owned(),
        _ => plan
            .configurations()
            .iter()
            .filter_map(|id| session.frame(*id))
            .map(|f| format!("#{} {}", f.index, f.codec.short_name()))
            .collect::<Vec<_>>()
            .join("  ·  "),
    };
    if plan.prefix_units > 0 {
        configs.push_str(&t!("export_prefixes", count = plan.prefix_units));
    }
    let row = |id: &'static str, label: Cow<'static, str>, value: String, emphasis: bool| {
        readout(id, format!("{label} · {value}"))
            .w_full()
            .flex()
            .gap_2()
            .items_start()
            .min_h(metrics().row - px(3.))
            .text_size(metrics().font)
            .child(
                div()
                    .flex_none()
                    .w(metrics().font * 6.)
                    .text_color(colors::text_secondary())
                    .child(label),
            )
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .text_right()
                    .font_weight(if emphasis {
                        gpui::FontWeight::SEMIBOLD
                    } else {
                        gpui::FontWeight::NORMAL
                    })
                    .text_color(if emphasis {
                        colors::accent()
                    } else {
                        colors::text_primary()
                    })
                    .child(value),
            )
    };
    let size = if plan.total_bytes < 1024 {
        bytes(plan.total_bytes)
    } else {
        format!("{} · {} B", bytes(plan.total_bytes), plan.total_bytes)
    };
    let mut details = div()
        .w_full()
        .flex()
        .flex_col()
        .gap_1()
        .child(row(
            "export-requested",
            t!("export_requested"),
            range_label(requested, end),
            false,
        ))
        .child(row(
            "export-actual",
            t!("export_actual"),
            range_label(start, end),
            true,
        ));
    if let Some(tracks) = plan.selected_tracks() {
        let included = [tracks.video, tracks.audio]
            .into_iter()
            .flatten()
            .filter_map(|id| session.track(id))
            .map(track_label)
            .collect::<Vec<_>>()
            .join("  ·  ");
        details = details.child(row(
            "export-tracks-included",
            t!("export_tracks"),
            included,
            true,
        ));
    }
    if start < requested {
        details = details.child(row(
            "export-alignment",
            t!("export_alignment"),
            t!(
                "export_aligned",
                frame = start,
                distance = requested - start
            )
            .into_owned(),
            false,
        ));
    }
    details
        .child(row(
            "export-config",
            if plan.is_remux() {
                t!("export_track_config")
            } else {
                t!("export_extra_config")
            },
            configs,
            false,
        ))
        .child(row(
            "export-size",
            if plan.is_remux() {
                t!("export_payload")
            } else {
                t!("export_estimate")
            },
            size,
            false,
        ))
        .children(
            plan_warnings(session, &plan)
                .into_iter()
                .enumerate()
                .map(|(i, text)| {
                    readout(("export-warning", i), text.clone())
                        .text_size(metrics().small)
                        .text_color(colors::warning())
                        .child(text)
                }),
        )
}

type Completion = Box<dyn FnOnce(Option<ExportRequest>, &mut App)>;

struct ExportDialog {
    session: Arc<AnalysisSession>,
    title: String,
    source_hint: String,
    align: bool,
    selected_tracks: Option<ExportTracks>,
    presets: Presets,
    start: Entity<InputState>,
    end: Entity<InputState>,
    complete: Option<Completion>,
    _subscriptions: Vec<Subscription>,
}

pub(crate) fn open(
    tab: &SessionState,
    window: &mut Window,
    cx: &mut App,
    complete: impl FnOnce(Option<ExportRequest>, &mut App) + 'static,
) {
    let presets = Presets::new(tab);
    let (first, last) = presets.initial();
    let start = cx.new(|cx| InputState::new(window, cx).default_value(first.to_string()));
    let end = cx.new(|cx| InputState::new(window, cx).default_value(last.to_string()));
    let form = cx.new(|cx: &mut Context<ExportDialog>| {
        let subscriptions = vec![
            cx.subscribe_in(&start, window, ExportDialog::on_input),
            cx.subscribe_in(&end, window, ExportDialog::on_input),
            // Escape, the close button and programmatic dismissal all release
            // the form. Complete a pending export task once in every case.
            cx.on_release(|form, cx| {
                if let Some(complete) = form.complete.take() {
                    complete(None, cx);
                }
            }),
        ];
        ExportDialog {
            session: tab.session.clone(),
            title: tab.title.clone(),
            source_hint: source_hint(tab),
            align: true,
            selected_tracks: None,
            presets,
            start,
            end,
            complete: Some(Box::new(complete)),
            _subscriptions: subscriptions,
        }
    });
    let initial_focus = Cell::new(true);
    window.open_dialog(cx, move |dialog, window, cx| {
        if initial_focus.replace(false) {
            let start = form.read(cx).start.clone();
            focus_input(&start, window, cx);
        }
        dialog
            .title(t!("export_title"))
            .centered()
            .w(px(522.) * crate::design::current().text_size.factor())
            .overlay_closable(false)
            .on_ok(|_, _, _| false)
            .child(form.clone())
    });
}

fn focus_input(input: &Entity<InputState>, window: &mut Window, cx: &mut App) {
    input.update(cx, |state, cx| {
        state.focus(window, cx);
        state.select_all(window, cx);
    });
}

impl ExportDialog {
    fn on_input(
        &mut self,
        input: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Change => cx.notify(),
            InputEvent::PressEnter { .. } if input == &self.start => {
                focus_input(&self.end, window, cx)
            }
            InputEvent::PressEnter { .. } => self.submit(window, cx),
            _ => {}
        }
    }

    fn preview(&self, cx: &App) -> Result<ExportPlan, PreviewError> {
        preview(
            &self.session,
            &self.start.read(cx).value(),
            &self.end.read(cx).value(),
            self.align,
            self.selected_tracks,
        )
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Ok(preview) = self.preview(cx)
            && let Some(complete) = self.complete.take()
        {
            window.close_dialog(cx);
            complete(Some(preview.request()), cx);
        }
    }

    fn track_choices(&self, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        let choices = self.session.tracks.iter().filter_map(|track| {
            let kind = track.kind;
            let label = match kind {
                TrackKind::Audio => t!("action_audio"),
                TrackKind::Video => t!("action_video"),
                _ => return None,
            };
            let id = track.id;
            let mut next = self.selected_tracks.unwrap_or_default();
            let slot = if kind == TrackKind::Video {
                &mut next.video
            } else {
                &mut next.audio
            };
            let selected = *slot == Some(id);
            *slot = (!selected).then_some(id);
            let text = format!("{label} {}", track_label(track));
            Some(
                choice(("export-track", id.0 as usize), selected)
                    .label(text.clone())
                    .accessibility_label(format!("{} · {text}", t!("export_tracks")))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected_tracks = Some(next);
                        cx.notify();
                    })),
            )
        });
        div()
            .id("export-tracks")
            .max_h(metrics().row * 3.)
            .overflow_y_scroll()
            .flex()
            .flex_wrap()
            .gap_2()
            .child(
                choice("export-auto-tracks", self.selected_tracks.is_none())
                    .label(t!("export_auto_tracks"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.selected_tracks = None;
                        cx.notify();
                    })),
            )
            .children(choices)
    }

    fn set_range(
        &self,
        (first, last): (usize, usize),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start.update(cx, |state, cx| {
            state.set_value(first.to_string(), window, cx)
        });
        self.end.update(cx, |state, cx| {
            state.set_value(last.to_string(), window, cx)
        });
        cx.notify();
    }
}

impl Render for ExportDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let preview = self.preview(cx);
        let enabled = preview.is_ok() && self.complete.is_some();
        let presets = [
            ("export-all", t!("export_all"), Some(self.presets.all)),
            (
                "export-current",
                t!("export_current"),
                self.presets.selected,
            ),
            (
                "export-timeline",
                t!("export_timeline"),
                self.presets.marked,
            ),
        ];
        let details = match preview {
            Ok(plan) => plan_details(&self.session, plan),
            Err(error) => {
                let message = error.user_message();
                div().child(
                    readout("invalid-range", message.clone())
                        .text_color(colors::danger())
                        .child(message),
                )
            }
        };
        let input = |label: Cow<'static, str>, state: &Entity<InputState>| {
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().text_xs().child(label.clone()))
                .child(Input::new(state).small().aria_label(label))
        };
        let mp4 = self.session.export_capability() == ExportCapability::Remux;
        let rules = if mp4 {
            t!("export_mp4_help")
        } else {
            t!("export_help")
        };
        let source = format!("{} · #0–#{}", self.source_hint, self.presets.all.1);
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3()
            .text_sm()
            .child(
                readout("export-source", format!("{} · {source}", self.title))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().truncate().child(self.title.clone()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(colors::text_secondary())
                            .child(source),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .children(presets.into_iter().filter_map(|(id, label, range)| {
                        let range = range?;
                        Some(action(id).outline().label(label).on_click(cx.listener(
                            move |this, _, window, cx| this.set_range(range, window, cx),
                        )))
                    })),
            )
            .child(
                div()
                    .flex()
                    .gap_3()
                    .child(input(t!("export_start"), &self.start))
                    .child(input(t!("export_end"), &self.end)),
            )
            .children(mp4.then(|| self.track_choices(cx)))
            .child(
                readout("export-rules", rules.clone())
                    .text_size(metrics().small)
                    .text_color(colors::text_secondary())
                    .child(rules),
            )
            .children(
                self.session
                    .tracks
                    .iter()
                    .any(|track| track.kind == analyzer_core::TrackKind::Video)
                    .then(|| {
                        let form = cx.entity();
                        crate::components::segmented(
                            "export-align",
                            t!("export_start_mode"),
                            self.align,
                            &[(t!("export_keyframe"), true), (t!("export_exact"), false)],
                            move |value, _, cx| {
                                form.update(cx, |this, cx| {
                                    this.align = value;
                                    cx.notify();
                                });
                            },
                        )
                    }),
            )
            .child(
                div()
                    .rounded_md()
                    .p_3()
                    .min_h(px(68.))
                    .bg(colors::bg_surface())
                    .border_1()
                    .border_color(colors::border())
                    .child(details),
            )
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        tool("cancel-export")
                            .label(t!("export_cancel"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        primary("save-export")
                            .label(t!("export_save"))
                            .disabled(!enabled)
                            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_app::SessionId;
    use analyzer_inputs::{EntityAnchor, FrameId, SessionOrigin, demo, export_sample_bytes};

    fn preview(
        session: &AnalysisSession,
        first: &str,
        last: &str,
    ) -> Result<ExportPlan, PreviewError> {
        super::preview(session, first, last, true, None)
    }

    fn tab() -> SessionState {
        let session =
            analyzer_inputs::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None)
                .unwrap();
        SessionState::new(SessionId(1), "demo".into(), None, false, session).0
    }

    #[test]
    fn export_labels_disambiguate_the_same_source_track_across_initializations() {
        use analyzer_core::{PacketId, TrackId};
        let mut track = tab().session.tracks[0].clone();
        track.id = TrackId(0);
        track.source_track_id = Some(7);
        track.init_packet = Some(PacketId(1));
        let first = track_label(&track);
        assert!(first.starts_with("#0 "));
        assert!(first.ends_with("MP4 ID 7 · moov #1"));
        track.id = TrackId(2);
        track.init_packet = Some(PacketId(8));
        let later = track_label(&track);
        assert!(later.starts_with("#2 "));
        assert!(later.ends_with("MP4 ID 7 · moov #8"));
    }

    #[test]
    fn nested_http_packet_uses_its_media_record_as_the_export_preset() {
        use analyzer_app::{AppCommand, WorkspaceEngine};
        let session = demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap();
        let (mut engine, _) = WorkspaceEngine::new(vec![("capture".into(), None, session)]);
        engine.reduce(AppCommand::TraceFrame {
            frame: FrameId(9),
            http: true,
        });
        let tab = engine.active_tab();
        assert!(matches!(tab.selection.anchor, EntityAnchor::Transport(_)));
        assert!(tab.inspected_packet().is_some());
        assert_eq!(Presets::new(tab).initial(), (9, 9));
        assert!(source_hint(tab).contains("HTTP"));
        assert!(source_hint(tab).contains("Rebuild FLV"));
        assert_eq!(tab.effective_export_range().unwrap().end_frame, 9);
    }

    #[test]
    fn unselected_media_has_a_full_range_and_marks_override_the_current_frame() {
        let mut tab = tab();
        tab.select_anchor(EntityAnchor::ContainerHeader, true);
        let last = tab.session.frames.len() - 1;
        assert!(available(&tab));
        assert_eq!(Presets::new(&tab).initial(), (0, last));
        tab.select_anchor(EntityAnchor::Frame(FrameId(4)), true);
        assert_eq!(Presets::new(&tab).initial(), (4, 4));
        tab.set_frame_range((7, last));
        assert_eq!(Presets::new(&tab).initial(), (7, last));
        tab.set_frame_range((7, 2));
        assert_eq!(Presets::new(&tab).initial(), (2, 7));
        tab.clear_range();
        tab.set_frame_range((0, 6));
        assert_eq!(Presets::new(&tab).initial(), (0, 6));
        Arc::make_mut(&mut tab.session).origin = SessionOrigin::LiveTransport;
        assert!(!available(&tab));
        let error = preview(&tab.session, "0", "1").unwrap_err();
        assert!(matches!(
            yams_diagnostics::find_source::<AnalyzerError>(&error),
            Some(AnalyzerError::UnsupportedFormat(_))
        ));
    }

    #[test]
    fn invalid_preview_retains_safe_fields_and_numeric_causes_until_render() {
        let tab = tab();
        let max = tab.session.frames.len() - 1;
        let overflow = format!("{}0", usize::MAX);
        let error = preview(&tab.session, "0", &overflow).unwrap_err();
        assert!(
            matches!(&error, PreviewError::Overflow { name: RecordField::Last, max: n, .. } if *n == max)
        );
        assert_eq!(
            yams_diagnostics::find_source::<ParseIntError>(&error)
                .unwrap()
                .kind(),
            &std::num::IntErrorKind::PosOverflow
        );
        assert_eq!(
            error.to_string(),
            format!("Last record number must be between 0 and {max}")
        );
        let message = error.user_message();
        assert!(message.contains(t!("last_record").as_ref()));
        assert!(message.contains(&max.to_string()));
        assert!(!message.contains('{'));
        let invalid = preview(&tab.session, "#private-value", "0").unwrap_err();
        assert!(matches!(invalid, PreviewError::Invalid(RecordField::First)));
        assert!(
            !format!("{invalid:?} {invalid} {}", invalid.user_message()).contains("private-value")
        );
        assert!(matches!(
            preview(&tab.session, "0", &(max + 1).to_string()),
            Err(PreviewError::Outside { name: RecordField::Last, max: n, value }) if n == max && value == max + 1
        ));
        assert!(matches!(
            preview(&tab.session, "#3", "2"),
            Err(PreviewError::Reversed { start: 3, end: 2 })
        ));
    }

    #[test]
    fn inputs_reject_missing_invalid_overflowing_reversed_and_out_of_bounds_frames() {
        let tab = tab();
        for (start, end) in [
            ("", "2"),
            ("1", " "),
            ("#", "2"),
            ("-1", "2"),
            ("1.2", "4"),
            ("1", "2e1"),
            ("0", "18446744073709551616"),
            ("8", "7"),
        ] {
            assert!(
                preview(&tab.session, start, end).is_err(),
                "{start:?} {end:?}"
            );
        }
        let count = tab.session.frames.len();
        assert!(preview(&tab.session, "0", &count.to_string()).is_err());
        let all = preview(&tab.session, "0", &(count - 1).to_string()).unwrap();
        assert_eq!(
            (all.output.start_frame, all.output.end_frame),
            (0, count - 1)
        );
        let single = preview(&tab.session, "#3", " 3 ").unwrap();
        assert_eq!((single.output.start_frame, single.output.end_frame), (3, 3));
    }

    #[test]
    fn first_picture_dependencies_are_visible_even_when_the_range_starts_with_audio() {
        // The shipped demo has a shorter first GOP than the parser fixture.
        let s = demo::http_flv_demo(analyzer_decode::build_decodable_demo_flv_bytes()).unwrap();
        let plan = super::preview(&s, "4", "9", false, None).unwrap();
        let first = plan.first_picture.unwrap();
        assert!(first.0 > 4);
        assert_eq!(
            s.frame(first).unwrap().kind,
            analyzer_core::FrameKind::VideoDelta
        );
        let warnings = plan_warnings(&s, &plan);
        assert!(
            warnings
                .iter()
                .any(|s| s.contains(&format!("First picture #{}", first.0)))
        );
        assert!(warnings.iter().any(|s| s.contains("#9")));
        assert!(plan_warnings(&s, &preview(&s, "4", "7").unwrap()).is_empty());
    }

    #[test]
    fn saving_uses_the_previewed_keyframe_and_never_edits_timeline_marks() {
        let mut tab = tab();
        tab.set_frame_range((1, 2));
        let clip = preview(&tab.session, "4", "7").unwrap();
        assert_eq!(clip.requested_start, 4);
        assert_eq!(clip.config_count, 2);
        let exact = super::preview(&tab.session, "4", "7", false, None).unwrap();
        assert_eq!(exact.output.start_frame, 4);
        assert_eq!(
            exact.total_bytes,
            export_sample_bytes(&tab.session, exact.output)
                .unwrap()
                .len()
        );
        assert_eq!(
            clip.total_bytes - exact.total_bytes,
            tab.session.frames[3].byte_range.len() + 4
        );
        assert_eq!((clip.output.start_frame, clip.output.end_frame), (3, 7));
        assert!(!clip.output.snap_to_gop_idr);
        let requested = ExportRange {
            start_frame: 4,
            end_frame: 7,
            snap_to_gop_idr: true,
        };
        assert_eq!(
            export_sample_bytes(&tab.session, clip.output).unwrap(),
            export_sample_bytes(&tab.session, requested).unwrap(),
        );
        assert_eq!(tab.frame_range(), Some((1, 2)));
    }
}
