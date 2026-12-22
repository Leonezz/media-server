//! Resizable measurements for the current selection. This entity observes
//! probe movement independently of the record list and the workbench chrome.
use analyzer_app::{AnalysisView, AppCommand, StageDataKind, TimingPoint, format_micros};
use analyzer_core::{EntityAnchor, FrameId};
use gpui::{
    App, Context, Div, FocusHandle, Focusable, InteractiveElement, IntoElement, ParentElement,
    Render, StatefulInteractiveElement as _, Styled, Subscription, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_kit::component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
};
use rust_i18n::t;

use crate::{
    components::{card_title, heading, readout},
    design::{colors, metrics},
    presenters::{PresenterRegistry, StageRenderContext},
    stores::AppServices,
    views::{audio, video},
};

pub struct MediaInspector {
    services: AppServices,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for MediaInspector {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl MediaInspector {
    pub fn new(services: AppServices, cx: &mut Context<Self>) -> Self {
        let mut reading = None;
        let subscriptions = vec![
            cx.observe(&services.audio_context, move |_, audio, cx| {
                // Transport ticks repaint the stage, never recompute the
                // per-frame inspection table while the cursor is unchanged.
                let next = audio
                    .read(cx)
                    .visible_plot(cx)
                    .map(|p| (p.image.id, p.probe, p.gap_selection()));
                if next != reading {
                    reading = next;
                    cx.notify();
                }
            }),
            cx.observe(&services.engine, |_, _, cx| cx.notify()),
            cx.observe(&services.video_preview, |_, _, cx| cx.notify()),
            cx.observe(&services.viewport, |this, _, cx| {
                if this
                    .services
                    .engine
                    .read(cx)
                    .engine
                    .try_active_tab()
                    .is_some_and(|tab| tab.analysis_view == AnalysisView::Video)
                {
                    cx.notify();
                }
            }),
        ];
        Self {
            services,
            focus: cx.focus_handle(),
            _subscriptions: subscriptions,
        }
    }

    fn metadata(&self, id: FrameId, cx: &App) -> Div {
        let tab = self.services.engine.read(cx).active_tab();
        let session = &tab.session;
        let Some(point) = TimingPoint::new(session, id) else {
            return note(t!("inspector_unavailable"));
        };
        let video = tab.analysis_view == AnalysisView::Video;
        let mut meta = group()
            .child(heading(t!("inspector_timestamps")))
            .child(value(
                t!("stage_record_size"),
                format!("{} B", session.frame_byte_len(id)),
            ))
            .child(value(
                t!("stage_track"),
                t!(
                    "inspector_packets",
                    track = point.track.0,
                    count = point.packets
                )
                .into_owned(),
            ))
            .when_some(point.pts, |el, pts| {
                el.child(value("PTS", format_micros(pts)))
            })
            .when_some(point.dts, |el, dts| {
                el.child(value("DTS", format_micros(dts)))
            })
            .when_some(point.arrival, |el, time| {
                el.child(value(t!("timing_first_packet"), format_micros(time)))
            });
        if video {
            meta = meta
                .when_some(point.pts.zip(point.dts), |el, (p, d)| {
                    el.child(value("PTS − DTS", format_micros(p.saturating_sub(d))))
                })
                .child(value("GOP", format!("#{}", point.gop)))
                .when_some(point.poc, |el, poc| el.child(value("POC", poc.to_string())));
        }
        if point.pts.is_none() && point.dts.is_none() {
            meta = meta.child(note(t!("inspector_no_time")));
        }
        meta
    }

    fn gap(&self, cx: &App) -> Div {
        let tab = self.services.engine.read(cx).active_tab();
        let mut content = group()
            .child(heading(t!("inspector_gap")))
            .when_some(tab.presentation_position(), |el, (_, time)| {
                el.child(value(t!("inspector_cursor"), format_micros(time)))
            })
            .child(note(if tab.analysis_view == AnalysisView::Audio {
                t!("inspector_audio_gap")
            } else {
                t!("inspector_video_gap")
            }));
        for (i, id) in tab.gap_neighbors().into_iter().enumerate() {
            let Some(id) = id else { continue };
            let Some(time) = tab.session.frame_time(id) else {
                continue;
            };
            let start = time.micros();
            let (label, at) = match (i, tab.session.audio_duration_us(id)) {
                (0, Some(duration)) => (
                    t!("inspector_prev_end"),
                    start.saturating_add_unsigned(duration),
                ),
                (0, None) => (t!("inspector_prev_pts"), start),
                _ => (t!("inspector_next_pts"), start),
            };
            content = content.child(value(label, format_micros(at)));
        }
        content
    }
}

impl Render for MediaInspector {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = self.services.engine.read(cx).active_tab();
        let view = tab.analysis_view;
        let audio = view == AnalysisView::Audio;
        let outer = div()
            .size_full()
            .flex()
            .flex_col()
            .bg(colors::bg_panel())
            .overflow_hidden();
        let details = div()
            .id(("inspector-details", view as usize))
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll();
        if let Some(step) = self.services.video_preview.read(cx).shown() {
            return outer.child(
                group()
                    .child(heading(format!(
                        "{} · #{}",
                        t!("inspector_video"),
                        step.id.0
                    )))
                    .child(note(t!("video_play_inspect"))),
            );
        }
        if tab.media_gap() {
            return outer.child(details.child(self.gap(cx)));
        }
        if audio
            && tab.audio_focus.scope == analyzer_app::AudioScope::Context
            && let Some(gap) = audio::inspector::gap(&self.services, cx)
        {
            return outer.child(details.child(gap));
        }
        let id = match (&tab.stage_data, view) {
            (StageDataKind::Video { frame_id, .. }, AnalysisView::Video)
            | (StageDataKind::Audio { frame_id, .. }, AnalysisView::Audio) => *frame_id,
            _ => return outer.child(group().child(note(t!("inspector_select")))),
        };
        let stage = StageRenderContext {
            services: &self.services,
            stage: &tab.stage_data,
        };
        let contributions = cx
            .global::<PresenterRegistry>()
            .stage_contributors()
            .into_iter()
            .filter_map(|provider| provider.inspect(&stage, cx));
        let body = if audio {
            audio::inspector::measurements(&self.services, contributions, cx)
        } else {
            video::inspector::measurements(&self.services, cx).children(contributions)
        };
        let svc = self.services.clone();
        outer
            .child(
                card_title(if audio {
                    t!("inspector_audio")
                } else {
                    t!("inspector_video")
                })
                .child(
                    div()
                        .text_size(metrics().font)
                        .text_color(colors::accent())
                        .child(format!("#{}", id.0)),
                ),
            )
            .child(details.child(body).child(self.metadata(id, cx)))
            .child(
                div()
                    .flex_none()
                    .p_2()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .border_t_1()
                    .border_color(colors::border())
                    .child(
                        Button::new("inspect-frame-bitstream")
                            .small()
                            .ghost()
                            .label(if audio {
                                t!("inspector_check_audio")
                            } else {
                                t!("inspector_check_frame")
                            })
                            .icon(gpui::assets::IconName::FileCode)
                            .on_click(move |_, w, cx| {
                                svc.dispatch(
                                    AppCommand::OpenInView {
                                        view: AnalysisView::Bitstream,
                                        anchor: EntityAnchor::Frame(id),
                                    },
                                    Some(w),
                                    cx,
                                )
                            }),
                    ),
            )
    }
}

pub(crate) fn stepper(services: &AppServices, audio: bool) -> Div {
    let frame = if audio {
        t!("inspector_audio_frame")
    } else {
        t!("inspector_video_frame")
    };
    let step = |forward: bool| {
        let target = services.clone();
        let label = format!(
            "{}{}",
            if forward {
                t!("inspector_next")
            } else {
                t!("inspector_prev")
            },
            frame
        );
        crate::components::icon_button(
            ("media-step", usize::from(forward)),
            if forward {
                gpui::assets::IconName::ChevronRight
            } else {
                gpui::assets::IconName::ChevronLeft
            },
            label,
        )
        .on_click(move |_, w, cx| {
            target.dispatch(
                AppCommand::StepFrame(if forward { 1 } else { -1 }),
                Some(w),
                cx,
            )
        })
    };
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap_1()
        .child(step(false))
        .child(step(true))
}

pub(crate) fn group() -> Div {
    div()
        .flex_none()
        .w_full()
        .flex()
        .flex_col()
        .items_start()
        .gap_1()
        .px_3()
        .py_2()
        .border_b_1()
        .border_color(colors::border())
}

pub(crate) fn value(
    label: impl Into<gpui::SharedString>,
    text: impl Into<gpui::SharedString>,
) -> gpui::Stateful<Div> {
    let label = label.into();
    let text = text.into();
    readout(label.clone(), format!("{label} · {text}"))
        .w_full()
        .flex()
        .flex_none()
        .items_center()
        .justify_between()
        .flex_wrap()
        .gap_x_2()
        .min_h(px(19.))
        .text_size(metrics().font)
        .child(div().text_color(colors::text_secondary()).child(label))
        .child(div().text_color(colors::text_primary()).child(text))
}

pub(crate) fn note(text: impl Into<gpui::SharedString>) -> Div {
    div()
        .max_w_full()
        .text_size(metrics().small)
        .text_color(colors::text_secondary())
        .child(text.into())
}
