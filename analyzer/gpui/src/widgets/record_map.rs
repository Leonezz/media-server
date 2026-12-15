//! The same map is a timing lens and an optional companion to Syntax & Hex.
//! Positions and widths use an unpadded byte axis. Small targets have a
//! keyboard action and an accessible full label even below one text glyph.
use analyzer_app::{AppCommand, RecordLane, RecordMap, SessionState, SyntaxLayer};
use gpui::{
    Div, FontWeight, Hsla, InteractiveElement as _, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _, px, relative,
    rems,
};
use gpui_kit::component::{
    Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    tooltip::Tooltip,
};

use crate::{
    components::readout,
    design::{colors, metrics},
    stores::AppServices,
};

pub fn toggle(services: &AppServices, tab: &SessionState) -> Button {
    let svc = services.clone();
    Button::new("byte-map-toggle")
        .xsmall()
        .ghost()
        .label("Byte map")
        .selected(tab.record_map_open)
        .toggled(tab.record_map_open)
        .tooltip("Align transport, container and codec bytes within this record")
        .on_click(move |_, w, cx| svc.dispatch(AppCommand::ToggleRecordMap, Some(w), cx))
}

fn ink(layer: SyntaxLayer) -> Hsla {
    match layer {
        SyntaxLayer::Transport => colors::config(),
        SyntaxLayer::Container => colors::field(),
        SyntaxLayer::Codec => colors::accent(),
    }
}

fn lane(services: &AppServices, map: &RecordMap, row: &RecordLane) -> gpui::Stateful<Div> {
    let frame = map.frame;
    let color = ink(row.layer);
    let offset = |start: usize| (start - map.range.start) as f32 / map.range.len() as f32;
    let title = if row.omitted == 0 {
        row.label.clone()
    } else {
        format!("{} · {} parts omitted", row.label, row.omitted)
    };
    let axis = div()
        .relative()
        .flex_1()
        .min_w_0()
        .h_full()
        .overflow_hidden()
        .rounded(px(3.))
        .bg(colors::bg_canvas())
        .children(row.parts.iter().enumerate().map(|(idx, part)| {
            let field = part.field;
            let start = part.range.start;
            let len = part.range.len();
            let selected = map.cursor.is_some_and(|byte| part.range.contains(&byte));
            let overlap = map.field_overlap(part);
            let coverage = overlap.as_ref().map_or_else(String::new, |r| {
                format!(" · {} B of selected field", r.len())
            });
            let tint = if part.damaged {
                colors::danger()
            } else {
                color
            };
            let rx = part
                .received_at
                .map(|v| format!(" · Rx 0x{v:X}"))
                .unwrap_or_default();
            let transport = match part.field {
                analyzer_app::TimingField::Http(id) => format!(" · Transport #{}", id.0),
                _ => String::new(),
            };
            let status = if selected { " · selected" } else { "" };
            let label = format!("{} · {len} B", part.label);
            let hint = format!(
                "{} · {label}{transport} · Record #{} +{} · Media 0x{:X}{rx}{coverage}{status}",
                row.label,
                frame.0,
                start - map.range.start,
                start
            );
            // The span stays proportional even when it cannot fit a name.
            // Preserve the full name and both offsets in the tip and AX label.
            let width = len as f32 / map.range.len() as f32;
            let visible_label = if width < 0.06 {
                if width < 0.025 {
                    String::new()
                } else {
                    format!("{len} B")
                }
            } else if width < 0.22 {
                match part.label.as_str() {
                    "NAL length" => format!("Length · {len} B"),
                    "Truncated NAL" => format!("NAL ! · {len} B"),
                    "Media header" => format!("Header · {len} B"),
                    _ => label,
                }
            } else {
                label
            };
            let svc = services.clone();
            gpui::base::Button::new(("map-part", idx))
                .tab_stop(true)
                .selected(selected)
                .accessibility_label(hint.clone())
                .tooltip(move |window, cx| Tooltip::new(hint.clone()).build(window, cx))
                .absolute()
                .top_0()
                .left(relative(offset(start)))
                .h_full()
                .w(relative(width))
                .min_w_0()
                .bg(tint.opacity(if selected {
                    0.24
                } else if idx % 2 == 0 {
                    0.12
                } else {
                    0.07
                }))
                .text_color(if selected || part.damaged {
                    tint
                } else {
                    colors::text_primary()
                })
                .cursor_pointer()
                .hover(move |s| s.bg(tint.opacity(0.3)))
                .flex()
                .items_center()
                .justify_center()
                .overflow_hidden()
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .rounded(px(3.))
                        .border_1()
                        .border_color(if selected { tint } else { tint.opacity(0.42) }),
                )
                .when_some(overlap, |button, r| {
                    button.child(
                        div()
                            .absolute()
                            .bottom_0()
                            .left(relative((r.start - start) as f32 / len as f32))
                            .w(relative(r.len() as f32 / len as f32))
                            .h(px(2.5))
                            .bg(tint),
                    )
                })
                .when(!visible_label.is_empty(), |b| {
                    b.child(div().min_w_0().truncate().child(visible_label))
                })
                .on_click(move |_, w, cx| {
                    svc.dispatch(AppCommand::SelectTimingField { frame, field }, Some(w), cx)
                })
        }))
        .when_some(map.cursor, |el, cursor| {
            // Mark the offset at both edges without striking through labels.
            el.children([true, false].map(|top| {
                div()
                    .absolute()
                    .left(relative(offset(cursor)))
                    .when(top, |d| d.top_0())
                    .when(!top, |d| d.bottom_0())
                    .h(px(4.))
                    .w(px(2.))
                    .bg(colors::text_primary())
            }))
        });
    div()
        .id(("map-lane", row.layer as usize))
        .flex_none()
        .flex()
        .items_center()
        .w_full()
        .h(rems(1.25))
        .child(
            readout("lane-label", title.clone())
                .w(rems(4.7))
                .flex_none()
                .text_color(color)
                .truncate()
                .child(title),
        )
        .child(axis)
}

pub fn render(services: &AppServices, tab: &SessionState, map: &RecordMap) -> Div {
    let layers = tab.syntax_scope.layers.effective(map.layers);
    let damage = tab.damaged_length().map(|(_, declared, available)| {
        format!(
            "{declared} B declared · {available} B present · {} B missing",
            declared - available as u64
        )
    });
    let summary = damage.clone().unwrap_or_else(|| {
        map.field_span.as_ref().map_or_else(
            || "Byte scale".to_owned(),
            |r| format!("Field +{} · {} B", r.start - map.range.start, r.len()),
        )
    });
    let address = map.cursor.map_or_else(
        || "No mapped byte".to_owned(),
        |b| format!("+{}  ·  Media 0x{b:X}", b - map.range.start),
    );
    let label = format!("Record #{}  ·  {} B", map.frame.0, map.range.len());
    let omitted: usize = map
        .lanes
        .iter()
        .filter(|r| layers.contains(r.layer))
        .map(|r| r.omitted)
        .sum();
    div()
        .flex_none()
        .flex()
        .flex_col()
        .w_full()
        .py_1()
        .gap(px(2.))
        .text_size(metrics().small)
        .child(
            readout(
                "map-range",
                format!("{label} · {address} · {summary} · Proportional byte scale"),
            )
            .flex()
            .items_center()
            .gap_3()
            .whitespace_nowrap()
            .min_w_0()
            .child(
                div()
                    .flex_none()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(label),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(colors::text_secondary())
                    .child(address),
            )
            .child(div().flex_1())
            .when(omitted > 0, |el| {
                el.child(
                    div()
                        .text_color(colors::warning())
                        .child(format!("{omitted} parts omitted")),
                )
            })
            .child(
                div()
                    .text_color(if damage.is_some() {
                        colors::danger()
                    } else {
                        colors::text_muted()
                    })
                    .min_w_0()
                    .truncate()
                    .child(summary),
            ),
        )
        .children(
            map.lanes
                .iter()
                .filter(|r| layers.contains(r.layer))
                .map(|r| lane(services, map, r)),
        )
}
