use std::{cell::Cell, sync::Arc};

use analyzer_app::SessionState;
use analyzer_core::{AnalysisSession, ExportCapability, ExportPlan, ExportRange};
use gpui::{
    App, AppContext as _, Context, Entity, IntoElement, ParentElement, Render, Styled,
    Subscription, Window, div, px,
};
use gpui_kit::component::{
    Disableable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
};

use crate::{components::readout, design::colors};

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

fn preview(
    session: &AnalysisSession,
    first: &str,
    last: &str,
    align: bool,
) -> Result<ExportPlan, String> {
    let Some(max) = session.frames.len().checked_sub(1) else {
        return Err("No frames to export.".into());
    };
    let parse = |name: &str, text: &str| {
        let text = text.trim();
        let digits = text.strip_prefix('#').unwrap_or(text);
        if digits.is_empty() {
            return Err(format!("Enter the {name} frame."));
        }
        if !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("Use a whole number for the {name} frame."));
        }
        digits
            .parse::<usize>()
            .ok()
            .filter(|&n| n <= max)
            .ok_or_else(|| format!("The {name} frame must be between 0 and {max}."))
    };
    let start = parse("start", first)?;
    let end = parse("end", last)?;
    if start > end {
        return Err("The end frame must be at or after the start frame.".into());
    }
    session
        .export_plan(ExportRange {
            start_frame: start,
            end_frame: end,
            snap_to_gop_idr: align,
        })
        .map_err(|err| err.to_string())
}

fn plan_details(session: &AnalysisSession, plan: ExportPlan, align: bool) -> gpui::Div {
    let start = plan.output.start_frame;
    let end = plan.output.end_frame;
    let requested = plan.requested_start;
    let actual = if start < requested {
        format!("#{start}–#{end} · keyframe · {} extra", requested - start)
    } else if start == end {
        format!("#{start} · 1 record")
    } else {
        format!("#{start}–#{end} · {} records", end - start + 1)
    };
    let mut configs = match plan.config_count {
        0 => "None".to_owned(),
        1 if plan.flv_configs().is_empty() => "1 configuration record".to_owned(),
        n if plan.flv_configs().is_empty() => format!("{n} configuration records"),
        _ => plan
            .flv_configs()
            .iter()
            .filter_map(|id| session.frame(*id))
            .map(|frame| format!("#{} {}", frame.index, frame.codec.short_name()))
            .collect::<Vec<_>>()
            .join("  ·  "),
    };
    if plan.prefix_units == 1 {
        configs.push_str(" · 1 prefix unit");
    } else if plan.prefix_units > 1 {
        configs.push_str(&format!(" · {} prefix units", plan.prefix_units));
    }
    let row = |label: &'static str, value: String, color| {
        readout(label, format!("{label} · {value}"))
            .flex()
            .gap_2()
            .items_start()
            .child(
                div()
                    .w(px(126.))
                    .flex_none()
                    .text_color(colors::text_secondary())
                    .child(label),
            )
            .child(div().min_w_0().flex_1().text_color(color).child(value))
    };
    let mut details = div()
        .flex()
        .flex_col()
        .gap_1()
        .text_sm()
        .child(row(
            "Requested",
            format!("#{requested}–#{end} · inclusive"),
            colors::text_primary(),
        ))
        .child(row("Written range", actual, colors::accent()))
        .child(row("Added config", configs, colors::text_primary()))
        .child(row(
            "Output size",
            format!("{} B · all tracks", plan.total_bytes),
            colors::text_primary(),
        ));
    let warning = |id: &'static str, message: String| {
        readout(id, message.clone())
            .text_xs()
            .text_color(colors::warning())
            .child(message)
    };
    if plan.damaged_records > 0 {
        let message = match plan.damaged_records {
            1 => "This clip includes 1 damaged or dependent record.".to_owned(),
            count => format!("This clip includes {count} damaged or dependent records."),
        };
        details = details.child(warning("export-damage", message));
    }
    if matches!(
        session.frames[start].kind,
        analyzer_core::FrameKind::VideoDelta
    ) {
        let message = if align {
            "No earlier clean keyframe. The clip may require preceding pictures."
        } else {
            "The first picture may depend on earlier pictures outside this clip."
        };
        details = details.child(warning("export-dependency", message.to_owned()));
    }
    details
}

type Completion = Box<dyn FnOnce(Option<ExportRange>, &mut App)>;

struct ExportDialog {
    session: Arc<AnalysisSession>,
    title: String,
    align: bool,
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
    complete: impl FnOnce(Option<ExportRange>, &mut App) + 'static,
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
            align: true,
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
            .title("Export frame range")
            .centered()
            .w(px(520.))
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

    fn preview(&self, cx: &App) -> Result<ExportPlan, String> {
        preview(
            &self.session,
            &self.start.read(cx).value(),
            &self.end.read(cx).value(),
            self.align,
        )
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Ok(preview) = self.preview(cx)
            && let Some(complete) = self.complete.take()
        {
            window.close_dialog(cx);
            complete(Some(preview.output), cx);
        }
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
            ("All frames", Some(self.presets.all)),
            ("Selected frame", self.presets.selected),
            ("Timeline range", self.presets.marked),
        ];
        let details = match preview {
            Ok(plan) => plan_details(&self.session, plan, self.align),
            Err(message) => div().child(
                readout("invalid-range", message.clone())
                    .text_color(colors::danger())
                    .child(message),
            ),
        };
        let input = |label: &'static str, state: &Entity<InputState>| {
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().text_xs().child(label))
                .child(Input::new(state).small().aria_label(label))
        };
        let format = self.session.format.short_label();
        let snapshot = if self.session.origin == analyzer_core::SessionOrigin::ReconstructedFlv {
            " · Captured snapshot"
        } else {
            ""
        };
        let source = format!("{format} · Frames #0–#{}{snapshot}", self.presets.all.1);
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
                    .children(presets.into_iter().filter_map(|(label, range)| {
                        let range = range?;
                        Some(Button::new(label).small().outline().label(label).on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.set_range(range, window, cx)
                            }),
                        ))
                    })),
            )
            .child(
                div()
                    .flex()
                    .gap_3()
                    .child(input("Start frame", &self.start))
                    .child(input("End frame", &self.end)),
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
                            "Clip start",
                            self.align,
                            &[("Previous clean keyframe", true), ("Exact record", false)],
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
                    .child(details),
            )
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("cancel-export")
                            .small()
                            .ghost()
                            .label("Cancel")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("save-export")
                            .small()
                            .primary()
                            .label("Save as…")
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
    use analyzer_core::{EntityAnchor, FrameId, SessionOrigin, demo, export_sample_bytes};

    fn preview(session: &AnalysisSession, first: &str, last: &str) -> Result<ExportPlan, String> {
        super::preview(session, first, last, true)
    }

    fn tab() -> SessionState {
        let session =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        SessionState::new(SessionId(1), "demo".into(), None, false, session).0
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
    fn saving_uses_the_previewed_keyframe_and_never_edits_timeline_marks() {
        let mut tab = tab();
        tab.set_frame_range((1, 2));
        let clip = preview(&tab.session, "4", "7").unwrap();
        assert_eq!(clip.requested_start, 4);
        assert_eq!(clip.config_count, 2);
        let exact = super::preview(&tab.session, "4", "7", false).unwrap();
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
