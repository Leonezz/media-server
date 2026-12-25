//! Keep the bounded scan and its scroll state separate from the normal
//! timeline. The two rows share a viewport and one column per order position.

use analyzer_app::{
    AppCommand, PresentationBasis, SessionId, StageDataKind, project_reference_order,
};
use analyzer_core::{AnalysisSession, ClockDomain, EntityAnchor, FrameId};
use analyzer_runtime::reference_scan::{ReferenceScan, ScanFrame};
use gpui::{
    App, Div, Hsla, InteractiveElement, ParentElement, Pixels, ScrollHandle,
    StatefulInteractiveElement as _, Styled, div, prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    scroll::{Scrollbar, ScrollbarMode},
    tooltip::Tooltip,
};
use rust_i18n::t;

use crate::{
    design::{colors, metrics},
    stores::AppServices,
};

fn row_height() -> Pixels {
    (metrics().small * 2.9).ceil() + px(9.)
}

pub(super) fn height() -> Pixels {
    row_height() * 2. + px(4.) + Scrollbar::width()
}

#[derive(Default)]
pub(super) struct ReferenceLane {
    scroll: ScrollHandle,
    revealed: Option<(SessionId, FrameId, FrameId, usize)>,
}

impl ReferenceLane {
    pub(super) fn render(&mut self, services: &AppServices, cx: &App) -> Option<Div> {
        let store = services.engine.read(cx);
        let tab = store.active_tab();
        let StageDataKind::Video {
            frame_id: selected, ..
        } = tab.stage_data
        else {
            return None;
        };
        tab.session.picture_references(selected)?;
        let scan = store.active_reference_scan();
        if store.scan_running() && scan.is_none() {
            return Some(
                div()
                    .w_full()
                    .h(height())
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(colors::text_secondary())
                    .child(t!("ref_order_pending")),
            );
        }
        let scan = scan?;
        let frames = &scan.frames;
        let first = frames.first()?.id;
        let last = frames.last()?.id;
        let decoded: Vec<_> = frames.iter().map(|f| f.id).collect();
        let order = project_reference_order(&tab.session, &decoded);
        let (basis, message) = match &order {
            Some((PresentationBasis::Pts, _)) => ("PTS".into(), t!("scan_pts")),
            Some((PresentationBasis::Poc, _)) => ("POC".into(), t!("scan_poc")),
            None => (t!("video_unknown"), t!("scan_missing")),
        };
        let reveal = (tab.id, scan.anchor, selected, frames.len());
        if self.revealed != Some(reveal) {
            if let Some(i) = decoded.iter().position(|&id| id == selected) {
                self.scroll.scroll_to_item(i);
            }
            self.revealed = Some(reveal);
        }
        let mut scope = t!(
            "scan_range",
            first = first.0,
            last = last.0,
            count = frames.len()
        )
        .into_owned();
        if scan.truncated {
            scope.push_str(&t!("scan_truncated"));
        }
        if scan.cancelled {
            scope.push_str(&t!("scan_cancelled"));
        }
        if !decoded.contains(&selected) {
            scope.push_str(&t!("scan_outside", frame = selected.0));
        }
        let card =
            |frame: &ScanFrame, row| picture(services, &tab.session, scan, frame, selected, row);
        let label = |name, source| {
            div()
                .h(row_height())
                .flex()
                .flex_col()
                .justify_center()
                .child(name)
                .child(div().text_color(colors::text_secondary()).child(source))
        };
        let tip = format!("{scope}\n{message}");
        Some(
            div()
                .w_full()
                .h(height())
                .flex_none()
                .flex()
                .gap_2()
                .text_size(metrics().small)
                .child(
                    crate::components::readout("gop-scope", tip.clone())
                        .flex_none()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .whitespace_nowrap()
                        .tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx))
                        .child(label(t!("scan_decode"), t!("scan_number")))
                        .child(label(t!("scan_present"), basis)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .id("gop-order")
                                .flex()
                                .h(if order.is_some() {
                                    row_height() * 2. + px(4.)
                                } else {
                                    row_height()
                                })
                                .flex_none()
                                .min_w_0()
                                .gap(px(4.))
                                .overflow_x_scroll()
                                .track_scroll(&self.scroll)
                                .children(frames.iter().enumerate().map(|(i, frame)| {
                                    div()
                                        .flex_none()
                                        .w(metrics().small * 11.8)
                                        .flex()
                                        .flex_col()
                                        .gap(px(4.))
                                        .child(card(frame, false))
                                        .when_some(order.as_ref(), |col, (_, indices)| {
                                            col.child(card(&frames[indices[i]], true))
                                        })
                                })),
                        )
                        .when(order.is_none(), |el| {
                            el.child(
                                div()
                                    .h(row_height() + px(4.))
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .text_color(colors::warning())
                                    .child(div().truncate().child(message)),
                            )
                        })
                        .child(
                            div()
                                .relative()
                                .w_full()
                                .flex_none()
                                .h(Scrollbar::width())
                                .child(
                                    Scrollbar::horizontal(&self.scroll)
                                        .viewport_from_layout()
                                        .mode(ScrollbarMode::Always),
                                ),
                        ),
                ),
        )
    }
}

fn picture(
    services: &AppServices,
    session: &AnalysisSession,
    scan: &ReferenceScan,
    frame: &ScanFrame,
    selected: FrameId,
    presentation: bool,
) -> Button {
    let id = frame.id;
    let current = id == selected;
    let title = session.picture_references(id).map_or_else(
        || format!("#{} · POC ?", id.0),
        |p| format!("#{} · POC {}", id.0, p.poc),
    );
    let mut tip = format!("{title} · {}", super::references::scan_status(frame.status));
    if let Some(time) = session.frame_time(id)
        && matches!(
            time.domain,
            ClockDomain::MediaPts { .. } | ClockDomain::RtpClock { .. }
        )
    {
        tip.push_str(&format!(" · PTS {} ms", time.micros() as f64 / 1000.));
    }
    if let Some(f) = session.frame(id) {
        tip.push_str(&format!(" · GOP #{}", f.gop_index));
    }
    if frame.status == analyzer_runtime::reference_scan::ScanStatus::Unavailable {
        tip.push_str(&t!("ref_unavailable_hint"));
    }
    let link = scan
        .edge(id, selected)
        .map(|e| (id, selected, e))
        .or_else(|| scan.edge(selected, id).map(|e| (selected, id, e)));
    let (label, color): (String, Hsla) = if current {
        (t!("scan_selected").into(), colors::text_primary())
    } else if let Some((user, target, edge)) = link {
        tip.push_str(&t!("scan_lists", frame = user.0, source = target.0));
        match edge.coverage {
            Some(area) => {
                tip.push_str(&t!(
                    "scan_usage",
                    samples = area.used,
                    total = area.total,
                    unit = super::references::sample_unit(area)
                ));
                if area.used == 0 {
                    (t!("ref_unused_zero").into(), colors::text_secondary())
                } else if user == id {
                    (
                        t!("scan_uses", frame = selected.0).into_owned(),
                        colors::config(),
                    )
                } else {
                    (
                        t!("scan_used_by", frame = selected.0).into_owned(),
                        colors::audio(),
                    )
                }
            }
            None => {
                tip.push_str(&t!("scan_unverified"));
                (t!("scan_candidate").into(), colors::text_secondary())
            }
        }
    } else {
        let color = if frame.status.is_verified() {
            colors::text_secondary()
        } else {
            colors::warning()
        };
        (super::references::scan_status(frame.status).into(), color)
    };
    let services = services.clone();
    let (row, name) = if presentation {
        ("display", t!("scan_present"))
    } else {
        ("decode", t!("scan_decode"))
    };
    let button = Button::new((row, id.0 as usize))
        .xsmall()
        .w_full()
        .h(row_height())
        .selected(current)
        .accessibility_label(format!("{name} · {title} · {label}"))
        .tooltip(tip)
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .items_center()
                .text_size(metrics().small)
                .line_height(metrics().small * 1.36)
                .child(div().max_w_full().truncate().child(title))
                .child(
                    div()
                        .max_w_full()
                        .truncate()
                        .when(!current, |el| el.text_color(color))
                        .child(label),
                ),
        )
        .on_click(move |_, window, cx| {
            services.dispatch(
                AppCommand::SelectAnchor(EntityAnchor::Frame(id)),
                Some(window),
                cx,
            );
        });
    if current {
        button.primary()
    } else {
        button.outline()
    }
}
