//! Resizable measurements for the current selection. This entity observes
//! probe movement independently of the record list and the workbench chrome.
use analyzer_app::{
    AnalysisView, AppCommand, StageDataKind, TimingField, TimingPoint, format_micros,
};
use analyzer_core::{EntityAnchor, FrameId, FrameKind};
use gpui::{
    AnyElement, App, Context, Div, FocusHandle, Focusable, InteractiveElement, IntoElement,
    ParentElement, Render, RenderOnce, ScrollHandle, SharedString, StatefulInteractiveElement as _,
    Styled, Subscription, Window, assets::IconName, div, prelude::FluentBuilder as _, px,
};
use gpui_kit::component::{
    Icon, Sizable as _,
    collapsible::Collapsible,
    scroll::{Scrollbar, ScrollbarMode},
};
use rust_i18n::t;

use crate::{
    components::{data::action_row, heading, readout, tool, toolbar_icon, workspace::PanelBounds},
    design::{colors, layout::InspectorLayout, metrics},
    presenters::{PresenterRegistry, StageRenderContext},
    stores::AppServices,
    views::{audio, video},
};

pub struct MediaInspector {
    services: AppServices,
    focus: FocusHandle,
    bounds: PanelBounds,
    scroll: [ScrollHandle; 2],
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
        let mut channel = None;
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
            cx.observe(&services.viewport, move |this, vp, cx| {
                let next = &vp.read(cx).audio_reading;
                let changed = channel.as_ref() != next.as_ref();
                if changed {
                    channel = next.clone();
                }
                if this
                    .services
                    .engine
                    .read(cx)
                    .engine
                    .try_active_tab()
                    .is_some_and(|tab| {
                        tab.analysis_view == AnalysisView::Video
                            || changed && tab.analysis_view == AnalysisView::Audio
                    })
                {
                    cx.notify()
                }
            }),
        ];
        Self {
            services,
            focus: cx.focus_handle(),
            bounds: PanelBounds::default(),
            scroll: Default::default(),
            _subscriptions: subscriptions,
        }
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
        for (i, point) in tab.gap_points().into_iter().enumerate() {
            let Some(point) = point else { continue };
            let start = point.at;
            let (label, at) = match (i, tab.session.audio_duration_us(point.id)) {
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
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = self.services.engine.read(cx).active_tab();
        let view = tab.analysis_view;
        let audio = view == AnalysisView::Audio;
        let layout = InspectorLayout::new(self.bounds.logical(window).0);
        let scroll = &self.scroll[usize::from(audio)];
        let outer = self.bounds.measure(
            div()
                .size_full()
                .flex()
                .flex_col()
                .bg(colors::bg_panel())
                .overflow_hidden(),
        );
        let details = div()
            .id(("inspector-details", view as usize))
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .track_scroll(scroll)
            .overflow_y_scroll();
        let scrollable = |content| {
            div()
                .relative()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .child(content)
                .child(
                    Scrollbar::vertical(scroll)
                        .id(("inspector-scroll", view as usize))
                        .mode(ScrollbarMode::Always),
                )
        };
        if let Some(step) = self.services.video_preview.read(cx).shown() {
            let pin = analyzer_app::VideoPin {
                frame: step.id,
                selection: step.selection,
            };
            let mut summary = group().child(section_title(
                t!("inspector_playing"),
                format!("#{}", pin.label()),
            ));
            if let Some(at) = step.at {
                summary = summary
                    .child(headline(format_micros(at)))
                    .child(note(t!("inspector_display")));
            }
            let producer = step
                .selection
                .producer(&tab.session, step.id)
                .map_or(step.id, |a| a.record);
            if let Some(frame) = tab.session.frame(producer) {
                summary = summary.child(note(format!(
                    "T{} · {} · {}",
                    frame.track_id.0,
                    frame.codec.short_name(),
                    analyzer_app::frame_badge(&tab.session, frame)
                )));
            }
            return outer.child(scrollable(
                details.child(summary.child(note(t!("video_play_inspect")))),
            ));
        }
        if tab.media_gap() {
            return outer.child(scrollable(details.child(self.gap(cx))));
        }
        if audio
            && tab.audio_focus.scope == analyzer_app::AudioScope::Context
            && let Some(gap) = audio::inspector::gap(&self.services, cx)
        {
            return outer.child(scrollable(details.child(gap)));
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
            .filter_map(|provider| provider.inspect(&stage, layout, cx));
        let body = if audio {
            audio::inspector::measurements(&self.services, contributions, layout, cx)
        } else {
            video::inspector::measurements(&self.services, layout, cx)
                .children(contributions)
                .child(record(
                    tab,
                    id,
                    layout,
                    t!("inspector_timestamps"),
                    Vec::new(),
                    None,
                ))
                .children(video::inspector::color_details(&self.services, layout, cx))
        };
        let svc = self.services.clone();
        let title = match (audio, layout.content < 205.) {
            (true, true) => t!("inspector_audio_frame"),
            (false, true) => t!("inspector_video_frame"),
            (true, false) => t!("inspector_audio"),
            (false, false) => t!("inspector_video"),
        };
        let action = if audio {
            t!("inspector_check_audio")
        } else {
            t!("inspector_check_frame")
        };
        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .px(metrics().padding)
            .min_h(metrics().toolbar + px(4.))
            .border_b_1()
            .border_color(colors::border())
            .child(heading(title).min_w_0())
            .child(
                div()
                    .flex_1()
                    .text_size(metrics().font)
                    .text_color(colors::accent())
                    .child(match (&tab.stage_data, tab.session.frame(id)) {
                        (StageDataKind::Video { meta, .. }, Some(f)) if layout.content >= 298. => {
                            format!(
                                "T{} · #{} · {}",
                                f.track_id.0,
                                tab.current_video_pin().map_or_else(
                                    || id.0.to_string(),
                                    analyzer_app::VideoPin::label
                                ),
                                meta.kind_badge
                            )
                        }
                        (_, Some(f)) if layout.content >= 225. => {
                            format!("T{} · #{}", f.track_id.0, id.0)
                        }
                        _ => format!("#{}", id.0),
                    }),
            )
            .child(
                toolbar_icon(
                    tool("inspect-frame-bitstream"),
                    gpui::assets::IconName::FileCode,
                    action,
                    layout.content < 372.,
                )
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
            );
        outer.child(header).child(scrollable(details.child(body)))
    }
}

/// Framing and capture headers can make the record larger than the
/// coded sample. Use the same source ranges as byte mapping and export.
pub(super) fn record_sizes(
    session: &analyzer_core::AnalysisSession,
    id: FrameId,
) -> impl Iterator<Item = (std::borrow::Cow<'static, str>, String)> + use<> {
    let bytes = session.frame_byte_len(id);
    let payload = session
        .frame(id)
        .map(|frame| session.sample_byte_len(frame))
        .filter(|&len| len != bytes);
    std::iter::once((t!("stage_record_size"), format!("{bytes} B")))
        .chain(payload.map(|len| (t!("map_payload"), format!("{len} B"))))
}

pub(crate) fn record(
    tab: &analyzer_app::SessionState,
    id: FrameId,
    layout: InspectorLayout,
    title: impl Into<gpui::SharedString>,
    extra: Vec<(std::borrow::Cow<'static, str>, String)>,
    link: Option<gpui_kit::component::button::Button>,
) -> Div {
    let section = stack();
    let session = &tab.session;
    let Some(point) = TimingPoint::for_preview(tab, id) else {
        return group()
            .child(heading(title))
            .when(!extra.is_empty(), |el| el.child(facts(layout, extra)))
            .child(note(t!("inspector_unavailable")));
    };
    let video = tab.analysis_view == AnalysisView::Video;
    let mut fields = vec![(
        t!("stage_track"),
        t!(
            "inspector_packets",
            track = point.track.0,
            count = point.packets
        )
        .into_owned(),
    )];
    if point.id != id {
        fields.push((t!("stage_record_number"), format!("#{}", point.id.0)));
    }
    fields.extend(record_sizes(session, point.id));
    if video {
        fields.push(("GOP".into(), format!("#{}", point.gop)));
        if let Some(poc) = point.poc {
            fields.push(("POC".into(), poc.to_string()));
        }
    }
    if let Some(arrival) = point.arrival {
        fields.push((t!("timing_first_packet"), format_micros(arrival)));
    }
    fields.extend(extra);
    let mut summary = format!("{} B", session.frame_byte_len(point.id));
    if let Some(pts) = point.pts {
        summary.push_str(&format!(" · {}", format_micros(pts)));
    }
    group().child(disclosure(
        "record-parameters",
        title,
        summary,
        section
            .child(timestamps(&point, layout))
            .child(facts(layout, fields))
            .when_some(link, |s, action| s.child(div().flex().child(action))),
    ))
}

/// An inspector uses a single reading order. Extra width holds related
/// readings together, rather than separating a label and its value.
pub(crate) fn stack() -> Div {
    div()
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .flex_none()
        .gap(metrics().gap)
}

pub(crate) fn headline(text: impl Into<SharedString>) -> Div {
    heading(text).text_size(metrics().title).max_w_full()
}

pub(crate) fn section_title(
    label: impl Into<SharedString>,
    context: impl Into<SharedString>,
) -> Div {
    div()
        .w_full()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_x_2()
        .child(heading(label).max_w_full())
        .child(note(context))
}

/// A local disclosure keeps navigation and the selected sample untouched.
/// The trigger stays in the keyboard order even when the body is hidden.
#[derive(IntoElement)]
struct Disclosure {
    id: &'static str,
    title: SharedString,
    summary: SharedString,
    body: AnyElement,
}

pub(crate) fn disclosure(
    id: &'static str,
    title: impl Into<SharedString>,
    summary: impl Into<SharedString>,
    body: impl IntoElement,
) -> impl IntoElement {
    Disclosure {
        id,
        title: title.into(),
        summary: summary.into(),
        body: body.into_any_element(),
    }
}

impl RenderOnce for Disclosure {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state = window.use_keyed_state(self.id, cx, |_, _| false);
        let open = *state.read(cx);
        let name = format!("{} · {}", self.title, self.summary);
        let label = if open {
            t!("inspector_hide", name = name)
        } else {
            t!("inspector_show", name = name)
        };
        let icon = if open {
            IconName::ChevronDown
        } else {
            IconName::ChevronRight
        };
        div().id(self.id).w_full().flex_none().child(
            Collapsible::new()
                .w_full()
                .open(open)
                .child(
                    action_row("toggle", label.into_owned())
                        .py_1()
                        .px_0()
                        .child(
                            Icon::new(icon)
                                .with_size(metrics().icon)
                                .text_color(colors::text_secondary()),
                        )
                        .child(section_title(self.title, self.summary).flex_1().min_w_0())
                        .on_click(move |_, _, cx| {
                            state.update(cx, |value, cx| {
                                *value = !*value;
                                cx.notify();
                            })
                        }),
                )
                .content(div().w_full().pt(metrics().gap).child(self.body)),
        )
    }
}

fn clock_delta(point: &TimingPoint) -> Option<String> {
    let diff = point.pts?.checked_sub(point.dts?)?;
    Some(match diff.cmp(&0) {
        std::cmp::Ordering::Greater => format!("+{}", format_micros(diff)),
        std::cmp::Ordering::Less => format_micros(diff),
        std::cmp::Ordering::Equal => t!("inspector_sync").into_owned(),
    })
}

pub(crate) fn timestamps(point: &TimingPoint, layout: InspectorLayout) -> Div {
    let times = [
        (t!("inspector_decode"), point.dts),
        (t!("inspector_display"), point.pts),
    ];
    if times.iter().all(|(_, t)| t.is_none()) {
        return note(t!("inspector_no_time"));
    }
    let times = times
        .into_iter()
        .filter_map(|(k, v)| Some((k, format_micros(v?))));
    stack()
        .when_some(clock_delta(point), |s, delta| {
            s.child(section_title(t!("inspector_times"), delta))
        })
        .child(fact_columns(layout, 104., times))
}

/// Include the actual pair even if the selected record was filtered out.
fn clock_range(point: &TimingPoint, neighbors: impl Iterator<Item = i64>) -> Option<(i64, i64)> {
    let (d, p) = (point.dts?, point.pts?);
    if d == p {
        return None;
    }
    Some(neighbors.fold((d.min(p), d.max(p)), |(lo, hi), v| (lo.min(v), hi.max(v))))
}

fn clock_position(v: i64, lo: i64, hi: i64) -> f32 {
    ((i128::from(v) - i128::from(lo)) as f64 / (i128::from(hi) - i128::from(lo)) as f64) as f32
}

fn clock_axis(tab: &analyzer_app::SessionState, current: &TimingPoint) -> Option<Div> {
    let (d, p) = (current.dts?, current.pts?);
    if d == p {
        return None;
    }
    let nearby = analyzer_app::timing_window(tab, 9, None)?;
    let (lo, hi) = clock_range(
        current,
        nearby
            .points
            .iter()
            .filter(|r| r.track == current.track)
            .flat_map(|r| [r.dts, r.pts])
            .flatten(),
    )?;
    let (a, b) = (clock_position(d, lo, hi), clock_position(p, lo, hi));
    let rail = gpui::canvas(
        |_, _, _| (),
        move |area, _, window, _| {
            use gpui::{Bounds, fill, point, size};
            let y = area.center().y;
            let x = |fraction: f32| area.left() + px(5.) + (area.size.width - px(10.)) * fraction;
            let line = |start: f32, end: f32| {
                Bounds::new(point(x(start), y - px(1.)), size(x(end) - x(start), px(2.)))
            };
            window.paint_quad(fill(line(0., 1.), colors::border()));
            window.paint_quad(fill(line(a.min(b), a.max(b)), colors::accent()));
            for (at, ink) in [(a, colors::delta()), (b, colors::accent())] {
                window.paint_quad(
                    fill(
                        Bounds::centered_at(point(x(at), y), size(px(8.), px(8.))),
                        ink,
                    )
                    .corner_radii(px(4.)),
                );
            }
        },
    )
    .w_full()
    .h(px(12.))
    .flex_none();
    Some(
        stack().gap_1().child(rail).child(
            div()
                .w_full()
                .flex()
                .flex_wrap()
                .justify_between()
                .child(note(format_micros(lo)))
                .child(note(format_micros(hi))),
        ),
    )
}

/// Both Timing tabs refer to the inspected record. In Syntax the measured
/// clocks can navigate directly to the tool's native field selection.
pub(crate) fn timing(
    services: &AppServices,
    preview: bool,
    width: f32,
    height: f32,
    cx: &App,
) -> Option<Div> {
    let tab = services.engine.read(cx).active_tab();
    let id = if preview {
        tab.selection.selected_frame?
    } else {
        tab.inspected_frame()?
    };
    let session = &tab.session;
    let frame = session.frame(id)?;
    let point = TimingPoint::new(session, id)?;
    let layout = InspectorLayout::new(width);
    let mut label = format!(
        "T{} · #{} · {}",
        point.track.0,
        id.0,
        frame.codec.short_name()
    );
    if matches!(tab.stage_data, StageDataKind::Video { .. }) && layout.content >= 260. {
        label.push_str(&format!(" · {}", analyzer_app::frame_badge(session, frame)));
    }
    let mut panel = group().gap_1().child(section_title(
        label,
        format!("{} B", session.frame_byte_len(id)),
    ));
    if frame.kind == FrameKind::Config {
        if height > 295. {
            panel = panel.child(note(t!("inspector_configuration")));
        }
        // Do not jump across a later configuration or assume a sample can decode.
        let track = session.track_frames(frame.track_id);
        if height >= 380.
            && let Some(&next) = track.get(track.partition_point(|fid| fid.0 <= id.0))
            && session.frame(next).is_some_and(|f| {
                matches!(
                    f.kind,
                    FrameKind::VideoKey | FrameKind::VideoDelta | FrameKind::Audio
                )
            })
        {
            let service = services.clone();
            panel = panel.child(
                div().flex().child(
                    tool("inspect-next-sample")
                        .label(t!("inspector_next_sample", id = next.0))
                        .on_click(move |_, w, cx| {
                            service.dispatch(
                                AppCommand::SelectAnchor(EntityAnchor::Frame(next)),
                                Some(w),
                                cx,
                            )
                        }),
                ),
            );
        }
        return Some(panel);
    }
    if height < 265. {
        return Some(panel);
    }
    let profile = session.format.profile;
    let values = [
        (
            TimingField::Decode,
            t!("inspector_decode"),
            point.dts,
            !profile.decode_fields.is_empty(),
            colors::delta(),
        ),
        (
            TimingField::Presentation,
            t!("inspector_display"),
            point.pts,
            !profile.presentation_fields.is_empty(),
            colors::accent(),
        ),
    ];
    let current = tab.selected_timing_field();
    let mut clocks = div()
        .w_full()
        .grid()
        .grid_cols(layout.columns(
            110.,
            values.iter().filter(|(_, _, v, _, _)| v.is_some()).count(),
        ))
        .gap_1();
    for (field, label, v, locatable, color) in values {
        let Some(v) = v else { continue };
        let time = format_micros(v);
        let content = stack()
            .gap_0()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .child(div().rounded_full().size(px(7.)).bg(color))
                    .child(note(label.clone()))
                    .when(locatable && !preview, |el| {
                        el.child(
                            Icon::new(IconName::LocateFixed)
                                .with_size(metrics().small)
                                .text_color(color),
                        )
                    }),
            )
            .child(heading(time.clone()));
        let service = services.clone();
        if locatable && !preview {
            clocks = clocks.child(
                action_row(
                    gpui::SharedString::from(label.clone()),
                    format!("{label} · {time}"),
                )
                .py_1()
                .px_1()
                .when(current == Some(field), |el| el.bg(colors::selected()))
                .child(content)
                .on_click(move |_, w, cx| {
                    service.dispatch(
                        AppCommand::SelectTimingField { frame: id, field },
                        Some(w),
                        cx,
                    )
                }),
            );
        } else {
            clocks = clocks.child(content.px_1().py_1())
        }
    }
    if point.pts.is_none() && point.dts.is_none() {
        return Some(panel.child(note(t!("inspector_no_time"))));
    }
    panel = panel.child(clocks);
    if let Some(delta) = clock_delta(&point) {
        let relation = format!("PTS − DTS   {delta}");
        // A presentation clock may be normalized by the input. Never label it
        // as the raw container time base or reconstruct source DTS from it.
        if height >= 570.
            && layout.content >= 248.
            && let Some(time) = session.frame_time(id)
            && time.numerator > 0
            && time.checked_micros().is_some()
        {
            let basis = stack()
                .child(facts(
                    layout,
                    [
                        (
                            t!("inspector_elapsed_ticks"),
                            time.elapsed_ticks.to_string(),
                        ),
                        (
                            t!("inspector_clock_basis"),
                            format!("{} / {} s", time.numerator, time.denominator),
                        ),
                    ],
                ))
                .child(note(t!("inspector_time_formula")));
            panel = panel.child(disclosure(
                "timing-basis",
                t!("inspector_time_calculation"),
                relation,
                basis,
            ));
        } else {
            panel = panel.child(note(relation).text_color(colors::accent()));
        }
    }
    if height >= 480. {
        panel = panel.children(clock_axis(tab, &point));
    }
    Some(panel)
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
        .gap(metrics().gap)
        .px(metrics().padding)
        .py(metrics().gap + px(2.))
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
        .flex_wrap()
        .gap_x_2()
        .min_h(px(19.))
        .text_size(metrics().font)
        .child(
            div()
                .max_w_full()
                .min_w(metrics().small * 6.)
                .text_color(colors::text_secondary())
                .child(label),
        )
        .child(
            div()
                .max_w_full()
                .text_color(colors::text_primary())
                .child(text),
        )
}

/// Keep a label with its value. Short readouts can share a row when
/// the inspector grows without pushing values to the far edge.
pub(crate) fn facts(
    layout: InspectorLayout,
    fields: impl IntoIterator<Item = (impl Into<gpui::SharedString>, String)>,
) -> Div {
    fact_columns(layout, 122., fields)
}

pub(crate) fn fact_columns(
    layout: InspectorLayout,
    min_width: f32,
    fields: impl IntoIterator<Item = (impl Into<gpui::SharedString>, String)>,
) -> Div {
    let fields: Vec<_> = fields.into_iter().collect();
    let columns = layout.columns(min_width, fields.len());
    if columns == 1 {
        return div()
            .w_full()
            .flex_none()
            .flex()
            .flex_col()
            .gap_1()
            .children(fields.into_iter().map(|(key, text)| value(key, text)));
    }
    div()
        .grid()
        .grid_cols(columns)
        .w_full()
        .min_w_0()
        .flex_none()
        .gap(metrics().gap)
        .children(fields.into_iter().map(|(key, text)| {
            let key = key.into();
            readout(key.clone(), format!("{key} · {text}"))
                .min_w_0()
                .flex()
                .flex_col()
                .text_size(metrics().font)
                .text_color(colors::text_primary())
                .child(note(key))
                .child(div().child(text))
        }))
}

pub(crate) fn note(text: impl Into<gpui::SharedString>) -> Div {
    div()
        .max_w_full()
        .text_size(metrics().small)
        .text_color(colors::text_secondary())
        .child(text.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::FrameKind;
    use analyzer_inputs::Inputs;

    #[test]
    fn clock_rail_includes_the_selection_and_preserves_signed_offsets() {
        let bytes = include_bytes!("../../../decode/tests/audio.mp4");
        let session = Inputs::from_bytes("audio.mp4", bytes.as_slice().into(), None).unwrap();
        let mut point = TimingPoint::new(&session, FrameId(6)).unwrap();
        point.pts = Some(99);
        point.dts = Some(1100);
        assert_eq!(clock_delta(&point).unwrap(), "−1.001 ms");
        assert_eq!(
            clock_range(&point, [100, 200].into_iter()),
            Some((99, 1100))
        );
        assert_eq!(
            clock_range(&point, [-200, 2400].into_iter()),
            Some((-200, 2400))
        );
        point.pts = Some(1_101);
        assert_eq!(clock_delta(&point).unwrap(), "+0.001 ms");
        point.pts = point.dts;
        assert_eq!(clock_delta(&point).unwrap(), t!("inspector_sync"));
        assert!(clock_range(&point, [0, 1].into_iter()).is_none());
        point.dts = None;
        assert_eq!(clock_delta(&point), None);
        assert!(clock_range(&point, [0, 1].into_iter()).is_none());
        point.dts = Some(i64::MIN);
        point.pts = Some(i64::MAX);
        assert_eq!(clock_delta(&point), None);
        assert_eq!(clock_position(0, i64::MIN, i64::MAX), 0.5);
        assert_eq!(clock_position(i64::MAX - 1, i64::MAX - 2, i64::MAX), 0.5);
    }

    #[test]
    fn inspector_separates_framing_from_payload_only_when_lengths_differ() {
        let bytes = include_bytes!("../../../inputs/src/demo_stereo.aac");
        let adts = Inputs::from_bytes("demo.aac", bytes.as_slice().into(), None).unwrap();
        assert_eq!(
            record_sizes(&adts, FrameId(3)).collect::<Vec<_>>(),
            vec![
                (t!("stage_record_size"), "332 B".to_string()),
                (t!("map_payload"), "325 B".to_string()),
            ]
        );

        let bytes = include_bytes!("../../../decode/tests/audio.mp4");
        let mp4 = Inputs::from_bytes("audio.mp4", bytes.as_slice().into(), None).unwrap();
        let frame = mp4
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Audio)
            .unwrap();
        assert_eq!(mp4.frame_byte_len(frame.id), mp4.sample_byte_len(frame));
        assert_eq!(record_sizes(&mp4, frame.id).count(), 1);
    }
}
