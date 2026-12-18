//! Keep the bounded scan and its scroll state separate from the normal
//! timeline. The two rows share a viewport and one column per order position.

use analyzer_app::{
    AppCommand, PresentationBasis, SessionId, StageDataKind, project_reference_order,
};
use analyzer_core::{AnalysisSession, ClockDomain, EntityAnchor, FrameId};
use analyzer_runtime::reference_scan::{ReferenceScan, ScanFrame};
use gpui::{
    App, Div, Hsla, InteractiveElement, ParentElement, ScrollHandle,
    StatefulInteractiveElement as _, Styled, div, prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};

use crate::{stores::AppServices, theme::colors};

const ROW: f32 = 52.;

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
        let view = services.viewport.read(cx).video.reference_graph?;
        if store.engine.secondary_tab().is_some() || view.source != tab.session.source_id {
            return None;
        }
        tab.session.picture_references(selected)?;
        let scan = store.active_reference_scan()?;
        let frames = &scan.frames;
        let first = frames.first()?.id;
        let last = frames.last()?.id;
        let decoded: Vec<_> = frames.iter().map(|f| f.id).collect();
        let order = project_reference_order(&tab.session, &decoded);
        let (basis, message) = match &order {
            Some((PresentationBasis::Pts, _)) => ("PTS", "Display order from media timestamps"),
            Some((PresentationBasis::Poc, _)) => {
                ("POC", "Estimated display order by POC within each GOP")
            }
            None => (
                "Unknown",
                "Display order unavailable · missing or ambiguous timing or POC",
            ),
        };
        let reveal = (tab.id, scan.anchor, selected, frames.len());
        if self.revealed != Some(reveal) {
            if let Some(i) = decoded.iter().position(|&id| id == selected) {
                self.scroll.scroll_to_item(i);
            }
            self.revealed = Some(reveal);
        }
        let mut scope = format!(
            "GOP scan  ·  #{}–#{}  ·  {} pictures",
            first.0,
            last.0,
            frames.len()
        );
        if scan.truncated {
            scope.push_str("  ·  Truncated");
        }
        if scan.cancelled {
            scope.push_str("  ·  Cancelled");
        }
        if !decoded.contains(&selected) {
            scope.push_str(&format!("  ·  #{} outside scan", selected.0));
        }
        let card =
            |frame: &ScanFrame, row| picture(services, &tab.session, scan, frame, selected, row);
        let label = |name, source| {
            div()
                .h(px(ROW))
                .flex()
                .flex_col()
                .justify_center()
                .child(name)
                .child(div().text_color(colors::text_secondary()).child(source))
        };
        Some(
            div()
                .w_full()
                .h(px(160.))
                .bg(colors::bg_panel())
                .border_b_1()
                .border_color(colors::border())
                .flex()
                .flex_col()
                .px_3()
                .py_1()
                .text_xs()
                .justify_around()
                .child(
                    div()
                        .id("gop-scope")
                        .flex()
                        .items_center()
                        .gap_3()
                        .overflow_x_scroll()
                        .whitespace_nowrap()
                        .child(div().flex_none().child(scope))
                        .child(
                            div()
                                .flex_none()
                                .text_color(if order.is_some() {
                                    colors::text_secondary()
                                } else {
                                    colors::warn_amber()
                                })
                                .child(message),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .gap_2()
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(label("Decode", "Frame ID"))
                                .child(label("Display", basis)),
                        )
                        .child(
                            div()
                                .id("gop-order")
                                .flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .overflow_x_scroll()
                                .track_scroll(&self.scroll)
                                .children(frames.iter().enumerate().map(|(i, frame)| {
                                    div()
                                        .flex_none()
                                        .w(px(124.))
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .child(card(frame, "decode"))
                                        .when_some(order.as_ref(), |col, (_, indices)| {
                                            col.child(card(&frames[indices[i]], "display"))
                                        })
                                })),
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
    row: &'static str,
) -> Button {
    let id = frame.id;
    let current = id == selected;
    let title = session.picture_references(id).map_or_else(
        || format!("#{} · POC ?", id.0),
        |p| format!("#{} · POC {}", id.0, p.poc),
    );
    let mut tip = format!("{title} · {}", frame.status.label());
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
    let link = scan
        .edge(id, selected)
        .map(|e| (id, selected, e))
        .or_else(|| scan.edge(selected, id).map(|e| (selected, id, e)));
    let (label, color): (String, Hsla) = if current {
        ("Selected".into(), colors::text_primary())
    } else if let Some((user, target, edge)) = link {
        tip.push_str(&format!("\n#{} lists #{}", user.0, target.0));
        match edge.coverage {
            Some(area) => {
                tip.push_str(&format!(
                    " · {} / {} visible luma samples use this picture",
                    area.used, area.total
                ));
                if area.used == 0 {
                    ("Unused · 0%".into(), colors::text_secondary())
                } else if user == id {
                    (format!("Uses #{}", selected.0), colors::config_cyan())
                } else {
                    (format!("Used by #{}", selected.0), colors::audio_emerald())
                }
            }
            None => {
                tip.push_str(" · Usage unknown");
                ("Candidate".into(), colors::warn_amber())
            }
        }
    } else {
        let color = if frame.status.is_verified() {
            colors::text_secondary()
        } else {
            colors::warn_amber()
        };
        (frame.status.label().into(), color)
    };
    let services = services.clone();
    let button = Button::new((row, id.0 as usize))
        .small()
        .w_full()
        .h(px(ROW))
        .selected(current)
        .accessibility_label(format!("{row} · {title} · {label}"))
        .tooltip(tip)
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .items_center()
                .text_xs()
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
