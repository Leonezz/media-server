//! The same map is a timing lens and an optional companion to Syntax & Hex.
//! Positions and widths use an unpadded byte axis. Small targets have a
//! keyboard action and an accessible full label even below one text glyph.
use analyzer_app::{AppCommand, RecordLane, RecordMap, SessionState, SyntaxLayer};
use gpui::{
    Div, FontWeight, Hsla, InteractiveElement as _, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _, px, relative,
    rems,
};
use gpui_kit::component::{button::Button, tooltip::Tooltip};
use rust_i18n::t;

use crate::{
    components::readout,
    design::{colors, metrics},
    stores::AppServices,
};

pub fn toggle(services: &AppServices, tab: &SessionState) -> Button {
    let svc = services.clone();
    crate::components::toggle(
        crate::components::tool("byte-map-toggle"),
        tab.record_map_open,
    )
    .label(t!("timing_map"))
    .tooltip(t!("map_align"))
    .on_click(move |_, w, cx| svc.dispatch(AppCommand::ToggleRecordMap, Some(w), cx))
}

fn ink(layer: SyntaxLayer) -> Hsla {
    match layer {
        SyntaxLayer::Transport => colors::config(),
        SyntaxLayer::Container => colors::field(),
        SyntaxLayer::Codec => colors::accent(),
    }
}

fn part_label(kind: analyzer_app::RecordPartKind, compact: bool) -> String {
    use analyzer_app::RecordPartKind::*;
    match kind {
        Wire(kind, number) => return format!("{} #{number}", kind.label),
        TagHeader => t!("map_tag"),
        MediaHeader if compact => t!("map_header"),
        MediaHeader => t!("map_media"),
        Header => t!("map_header"),
        ScriptData => t!("map_script"),
        Payload => t!("map_payload"),
        Stored => t!("map_bytes"),
        PayloadLength if compact => t!("map_length"),
        PayloadLength => t!("map_payload_length"),
        Nalu => "NAL".into(),
        TruncatedPayload if compact => "!".into(),
        TruncatedPayload => t!("map_truncated"),
        Obu => "OBU".into(),
        Configuration => t!("map_config"),
        StartCode => t!("map_start"),
        Syntax(name) => name.into(),
    }
    .into_owned()
}

/// The same byte fraction can have very different amounts of room in the
/// timing inspector and full bitstream view. Prefer a complete short name
/// or byte count to a one-character ellipsis inside a sliver.
fn caption(kind: analyzer_app::RecordPartKind, len: usize, full: String, em: f32) -> String {
    let fits = |s: &str| {
        s.chars()
            .map(|c| if c.is_ascii() { 0.65 } else { 1.0 })
            .sum::<f32>()
            + 0.45
            <= em
    };
    if fits(&full) {
        return full;
    }
    let name = part_label(kind, true);
    let shortened = format!("{name} · {len} B");
    if fits(&shortened) {
        return shortened;
    }
    if fits(&name) {
        return name;
    }
    let size = format!("{len} B");
    if fits(&size) {
        return size;
    }
    String::new()
}

fn lane(
    services: &AppServices,
    map: &RecordMap,
    row: &RecordLane,
    index: usize,
    width: f32,
) -> gpui::Stateful<Div> {
    let m = metrics();
    // Width is in unscaled points and includes the lane title and gutters.
    let em =
        (width - 110.).max(0.) * crate::design::current().text_size.factor() / f32::from(m.small);
    let frame = map.frame;
    let color = ink(row.layer);
    let offset = |start: usize| (start - map.range.start) as f32 / map.range.len() as f32;
    let title = if row.omitted == 0 {
        row.label.clone()
    } else {
        t!("map_omitted", segment = row.label, count = row.omitted).into_owned()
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
            let coverage = overlap
                .as_ref()
                .map_or_else(String::new, |r| t!("map_coverage", bytes = r.len()).into_owned());
            let damaged = part.kind == analyzer_app::RecordPartKind::TruncatedPayload;
            let tint = if damaged { colors::danger() } else { color };
            let rx = part
                .received_at
                .map(|v| format!(" · Rx 0x{v:X}"))
                .unwrap_or_default();
            let transport = match part.field {
                analyzer_app::TimingField::Wire(id) => t!("map_transport", record = id.0).into_owned(),
                _ => String::new(),
            };
            let status = if selected { t!("timing_selected") } else { "".into() };
            let label = format!("{} · {len} B", part_label(part.kind, false));
            let hint = t!("map_position", field = label, size = transport, coverage = rx, transport = coverage, suffix = status, label = row.label, record = frame.0, relative = start - map.range.start, media = start : {:X}).into_owned();
            // The span stays proportional even when it cannot fit a name.
            // Preserve the full name and both offsets in the tip and AX label.
            let width = len as f32 / map.range.len() as f32;
            let visible_label = caption(part.kind, len, label, width * em);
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
                .text_color(if selected || damaged {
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
        .id(("map-lane", index))
        .flex_none()
        .flex()
        .items_center()
        .w_full()
        .h(if width < 690. {
            (m.small * 1.65).ceil()
        } else {
            m.row - px(4.)
        })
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

pub fn render(services: &AppServices, tab: &SessionState, map: &RecordMap, width: f32) -> Div {
    let layers = tab.syntax_scope.layers.effective(map.layers);
    let damage = tab.damaged_length().map(|(_, lengths)| {
        t!(
            "map_declared",
            declared = lengths.declared_bytes.value,
            available = lengths.available_bytes.value,
            missing = lengths.missing_bytes.value
        )
        .into_owned()
    });
    let summary = damage.clone().unwrap_or_else(|| {
        map.field_span.as_ref().map_or_else(
            || t!("map_scale").into_owned(),
            |r| {
                t!(
                    "map_field",
                    offset = r.start - map.range.start,
                    bytes = r.len()
                )
                .into_owned()
            },
        )
    });
    let address = map.cursor.map_or_else(
        || t!("map_empty").into_owned(),
        |b| t!("map_address", offset = b : {:X}, position = b - map.range.start).into_owned(),
    );
    let label = t!("map_record", record = map.frame.0, bytes = map.range.len()).into_owned();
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
                t!(
                    "map_summary",
                    title = label,
                    size = address,
                    scale = summary
                )
                .into_owned(),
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
                        .child(t!("map_omit", count = omitted).into_owned()),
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
                .enumerate()
                .map(|(index, r)| lane(services, map, r, index, width)),
        )
}

#[cfg(test)]
mod tests {
    use super::{caption, part_label};
    use analyzer_app::RecordPartKind;

    #[test]
    fn small_spans_drop_text_before_losing_the_byte_axis() {
        let label = |em| {
            let kind = RecordPartKind::PayloadLength;
            caption(kind, 4, format!("{} · 4 B", part_label(kind, false)), em)
        };
        assert_eq!(label(20.), "Payload length · 4 B");
        assert_eq!(label(9.), "Length · 4 B");
        assert_eq!(label(5.), "Length");
        assert!(label(1.).is_empty());
        assert_eq!(
            caption(RecordPartKind::TagHeader, 11, "标签头 · 11 B".into(), 3.2),
            "11 B"
        );
    }
}
