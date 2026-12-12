use std::{cell::Cell, sync::Arc};

use analyzer_app::SessionState;
use analyzer_core::{AnalysisSession, ExportCapability, ExportRange};
use gpui::{
    App, AppContext as _, Context, Entity, IntoElement, ParentElement, Render, Styled,
    Subscription, Window, div, px,
};
use gpui_kit::component::{
    Disableable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
};

use crate::theme::colors;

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
        let selected = tab
            .selection
            .selected_frame
            .and_then(|id| tab.session.frame(id));
        Self {
            all: (0, tab.session.frames.len().saturating_sub(1)),
            selected: selected.map(|frame| (frame.index, frame.index)),
            marked: tab.normalized_mark_range(),
        }
    }

    fn initial(self) -> (usize, usize) {
        self.marked.or(self.selected).unwrap_or(self.all)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Preview {
    requested_start: usize,
    output: ExportRange,
}

fn preview(session: &AnalysisSession, first: &str, last: &str) -> Result<Preview, String> {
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
    Ok(Preview {
        requested_start: start,
        output: ExportRange {
            start_frame: session.export_start_frame(start),
            end_frame: end,
            snap_to_gop_idr: false,
        },
    })
}

type Completion = Box<dyn FnOnce(Option<ExportRange>, &mut App)>;

struct ExportDialog {
    session: Arc<AnalysisSession>,
    title: String,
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
            .w(px(460.))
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

    fn preview(&self, cx: &App) -> Result<Preview, String> {
        preview(
            &self.session,
            &self.start.read(cx).value(),
            &self.end.read(cx).value(),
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
            ("Marked range", self.presets.marked),
        ];
        let details = match preview {
            Ok(Preview {
                requested_start,
                output,
            }) => {
                let start = output.start_frame;
                let end = output.end_frame;
                let count = end - start + 1;
                let summary = if count == 1 {
                    format!("Export frame #{start}")
                } else {
                    format!("Export #{start}–#{end} · {count} frames")
                };
                let adjusted = start < requested_start;
                let detail = if adjusted {
                    format!(
                        "Starts at keyframe #{start} so frame #{requested_start} can play correctly."
                    )
                } else {
                    "Includes both endpoints and all tracks.".into()
                };
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(summary))
                    .child(
                        div()
                            .text_xs()
                            .text_color(if adjusted {
                                colors::warn_amber()
                            } else {
                                colors::text_secondary()
                            })
                            .child(detail),
                    )
            }
            Err(message) => div().text_color(colors::error_crimson()).child(message),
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
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3()
            .text_sm()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().truncate().child(self.title.clone()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(colors::text_secondary())
                            .child(format!(
                                "{format} · Frames #0–#{}{snapshot}",
                                self.presets.all.1
                            )),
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

    fn tab() -> SessionState {
        let session =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        SessionState::new(SessionId(1), "demo".into(), None, false, session).0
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
        tab.set_mark_in_at(7);
        assert_eq!(Presets::new(&tab).initial(), (7, last));
        tab.set_mark_out_at(2);
        assert_eq!(Presets::new(&tab).initial(), (2, 7));
        tab.clear_marks();
        tab.set_mark_out_at(6);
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
        tab.set_mark_range(Some((1, 2)));
        let clip = preview(&tab.session, "4", "7").unwrap();
        assert_eq!(clip.requested_start, 4);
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
        assert_eq!(tab.normalized_mark_range(), Some((1, 2)));
    }
}
