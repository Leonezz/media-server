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

use crate::{
    components::{card_title, heading, readout},
    design::{colors, metrics},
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
        let subscriptions = vec![
            cx.observe(&services.engine, |_, _, cx| cx.notify()),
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
            return note("Record unavailable");
        };
        let video = tab.analysis_view == AnalysisView::Video;
        let mut meta = group()
            .child(value(
                "Record size",
                format!("{} B", session.frame_byte_len(id)),
            ))
            .child(value(
                "Track",
                format!(
                    "T{} · {} {}",
                    point.track.0,
                    point.packets,
                    if point.packets == 1 {
                        "packet"
                    } else {
                        "packets"
                    }
                ),
            ))
            .when_some(point.pts, |el, pts| {
                el.child(value("PTS", format_micros(pts)))
            })
            .when_some(point.dts, |el, dts| {
                el.child(value("DTS", format_micros(dts)))
            })
            .when_some(point.arrival, |el, time| {
                el.child(value("First arrival", format_micros(time)))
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
            meta = meta.child(note("No media timestamps in this source."));
        }
        meta
    }

    fn gap(&self, cx: &App) -> Div {
        let tab = self.services.engine.read(cx).active_tab();
        let mut content = group()
            .child(heading("Coverage gap"))
            .when_some(tab.presentation_position(), |el, (_, time)| {
                el.child(value("Cursor", format_micros(time)))
            })
            .child(note(if tab.analysis_view == AnalysisView::Audio {
                "No decoded samples at this time. A gap does not establish silence or packet loss."
            } else {
                "No picture covers this time."
            }));
        for (i, id) in tab.gap_neighbors().into_iter().enumerate() {
            let Some(id) = id else { continue };
            let Some(time) = tab.session.frame_time(id) else {
                continue;
            };
            let start = time.micros();
            let (label, at) = match (i, tab.session.audio_duration_us(id)) {
                (0, Some(duration)) => ("Previous end", start.saturating_add_unsigned(duration)),
                (0, None) => ("Previous PTS", start),
                _ => ("Next PTS", start),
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
        if tab.media_gap() {
            return outer.child(details.child(self.gap(cx)));
        }
        let id = match (&tab.stage_data, view) {
            (StageDataKind::Video { frame_id, .. }, AnalysisView::Video)
            | (StageDataKind::Audio { frame_id, .. }, AnalysisView::Audio) => *frame_id,
            _ => return outer.child(group().child(note("Select a media frame for measurements."))),
        };
        let body = if audio {
            audio::inspector::measurements(&self.services, cx)
        } else {
            video::inspector::measurements(&self.services, id, cx)
        };
        let svc = self.services.clone();
        outer
            .child(
                card_title(if audio { "Frame levels" } else { "Picture" }).child(
                    div()
                        .text_size(metrics().font)
                        .text_color(colors::accent())
                        .child(format!("#{}", id.0)),
                ),
            )
            .child(details.child(self.metadata(id, cx)).child(body))
            .child(
                div()
                    .flex_none()
                    .p_2()
                    .border_t_1()
                    .border_color(colors::border())
                    .child(
                        Button::new("inspect-frame-bitstream")
                            .small()
                            .ghost()
                            .w_full()
                            .label("View bitstream")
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

pub(crate) fn group() -> Div {
    div()
        .flex_none()
        .w_full()
        .flex()
        .flex_col()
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
        .text_size(metrics().small)
        .text_color(colors::text_secondary())
        .child(text.into())
}
