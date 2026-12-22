//! One column per source record. Cells navigate using parsed IDs and spans.
//! The strip is bounded by the available width, never by total recording length.
use std::borrow::Cow;

use analyzer_app::{
    AppCommand, InterleaveWindow, InterleavedRecord, SessionState, SyntaxLayer,
    TimelineAxisMode as Clock, TimingField,
};
use analyzer_core::{EntityAnchor, FrameKind};
use gpui::{
    Div, FontWeight, Hsla, InteractiveElement as _, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, div, px, rems,
};
use gpui_kit::component::tooltip::Tooltip;
use rust_i18n::t;

use crate::{design::colors, stores::AppServices};

#[derive(Clone, Copy)]
enum Row {
    Record,
    Transport,
    Container,
    Codec,
    Time(Clock),
}

impl Row {
    fn label(self, model: &InterleaveWindow) -> Cow<'static, str> {
        match self {
            Self::Record => t!("stage_record"),
            Self::Transport => model.transport.clone(),
            Self::Container => model.container.into(),
            Self::Codec => t!("stage_codec"),
            Self::Time(Clock::Decode) => "DTS (ms)".into(),
            Self::Time(Clock::Presentation) => "PTS (ms)".into(),
            Self::Time(Clock::Arrival) => t!("timing_arrival_ms"),
            Self::Time(clock) => clock.label(),
        }
    }
}

struct Column<'a> {
    services: &'a AppServices,
    selected: Option<TimingField>,
    entry: &'a InterleavedRecord,
    current: bool,
    row: Row,
}

impl Column<'_> {
    fn button(
        &self,
        id: usize,
        text: String,
        hint: String,
        color: Hsla,
        field: Option<TimingField>,
    ) -> gpui::base::Button {
        let frame = self.entry.point.id;
        let current = self.current
            && match field {
                Some(TimingField::Packet(_) | TimingField::Wire(_))
                    if self.entry.transport.len() > 2 =>
                {
                    self.entry
                        .transport
                        .iter()
                        .any(|p| Some(p.field) == self.selected)
                }
                Some(_) => field == self.selected,
                None => self.selected.is_none() && matches!(self.row, Row::Record),
            };
        let suffix = if current {
            t!("timing_selected")
        } else {
            "".into()
        };
        let title = t!(
            "timing_record",
            label = hint,
            suffix = suffix,
            record = frame.0
        )
        .into_owned();
        let svc = self.services.clone();
        let action = match field {
            Some(field) => AppCommand::SelectTimingField { frame, field },
            None => AppCommand::SelectAnchor(EntityAnchor::Frame(frame)),
        };
        gpui::base::Button::new(("cell", id))
            .tab_stop(true)
            .accessibility_label(title.clone())
            .tooltip(move |window, cx| Tooltip::new(title.clone()).build(window, cx))
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .text_size(crate::design::metrics().small)
            .text_color(color)
            .font_weight(if self.current {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::NORMAL
            })
            .rounded(px(3.))
            .border_1()
            .border_color(if current {
                colors::accent()
            } else {
                gpui::transparent_black()
            })
            .selected(current)
            .hover(|style| style.bg(colors::accent_dim()))
            .cursor_pointer()
            .child(div().min_w_0().truncate().child(text))
            .on_click(move |_, window, cx| svc.dispatch(action.clone(), Some(window), cx))
    }

    fn parts(&self, cell: gpui::Stateful<Div>) -> gpui::Stateful<Div> {
        let parts = &self.entry.transport;
        if parts.len() <= 2 {
            return cell.children(parts.iter().enumerate().map(|(i, p)| {
                self.button(
                    i,
                    format!("#{}", p.number),
                    p.description.clone(),
                    colors::config(),
                    Some(p.field),
                )
            }));
        }
        // Avoid thousands of controls for one fragmented picture. Cycle through
        // verified parts in receive order, keeping the exact packet addressable.
        let position = self
            .current
            .then(|| parts.iter().position(|p| Some(p.field) == self.selected))
            .flatten();
        let next = position.map_or(0, |i| (i + 1) % parts.len());
        let label = position.map_or_else(
            || t!("timing_segments", count = parts.len()).into_owned(),
            |i| format!("#{} · {}/{}", parts[i].number, i + 1, parts.len()),
        );
        let hint = t!(
            "timing_open_segment",
            index = next + 1,
            count = parts.len(),
            details = parts[next].description
        )
        .into_owned();
        cell.child(self.button(0, label, hint, colors::config(), Some(parts[next].field)))
    }

    fn cell(&self) -> gpui::Stateful<Div> {
        let e = self.entry;
        let point = &e.point;
        let cell = div()
            .id(("source-record", point.id.0 as usize))
            .flex_1()
            .min_w_0()
            .h_full()
            .mx(px(1.))
            .rounded(px(3.))
            .flex()
            .items_center()
            .justify_center()
            .bg(if self.current {
                colors::selected()
            } else {
                colors::bg_surface()
            })
            .text_color(colors::text_muted());
        let color = if !e.visible {
            colors::text_muted()
        } else if self.current {
            colors::accent()
        } else {
            colors::text_primary()
        };
        let button = match self.row {
            Row::Record => self.button(
                0,
                format!("T{} · #{}", point.track.0, point.id.0),
                t!("timing_source_order", track = point.track.0).into_owned(),
                if point.damaged {
                    colors::danger()
                } else {
                    color
                },
                None,
            ),
            Row::Transport if !e.transport.is_empty() => return self.parts(cell),
            Row::Container if let Some(tag) = e.tag.as_deref() => self.button(
                0,
                tag.to_owned(),
                t!("timing_container", label = tag).into_owned(),
                color,
                Some(TimingField::Container),
            ),
            Row::Codec if let Some(label) = &e.coding => {
                let ink = match e.kind {
                    FrameKind::Audio => colors::audio(),
                    FrameKind::Config => colors::config(),
                    FrameKind::VideoDelta | FrameKind::VideoKey => colors::picture(e.badge),
                    _ => color,
                };
                self.button(
                    0,
                    label.clone(),
                    t!("timing_payload", kind = label).into_owned(),
                    ink,
                    Some(TimingField::Codec),
                )
            }
            Row::Time(axis)
                if point.value(axis).is_some()
                    && (matches!(
                        e.kind,
                        FrameKind::VideoKey | FrameKind::VideoDelta | FrameKind::Audio
                    ) || axis == Clock::Arrival) =>
            {
                let value = point.readout(axis);
                let field = match axis {
                    Clock::Decode => Some(TimingField::Decode),
                    Clock::Presentation => Some(TimingField::Presentation),
                    _ => None,
                };
                self.button(
                    0,
                    value.trim_end_matches(" ms").to_owned(),
                    format!("{} {value}", axis.label()),
                    color,
                    field,
                )
            }
            _ => return cell.child("—"),
        };
        cell.child(button)
    }
}

pub(super) fn render(
    services: &AppServices,
    tab: &SessionState,
    model: &InterleaveWindow,
) -> gpui::Stateful<Div> {
    let layers = tab.syntax_scope.layers.effective(model.layers);
    let selected = tab.selected_timing_field();
    let mut rows = vec![Row::Record];
    for (layer, row) in [
        (SyntaxLayer::Transport, Row::Transport),
        (SyntaxLayer::Container, Row::Container),
        (SyntaxLayer::Codec, Row::Codec),
    ] {
        if layers.contains(layer) {
            rows.push(row);
        }
    }
    for clock in [Clock::Decode, Clock::Presentation, Clock::Arrival] {
        if model.records.iter().any(|r| r.point.value(clock).is_some()) {
            rows.push(Row::Time(clock));
        }
    }
    if rows.iter().all(|r| !matches!(r, Row::Time(_)))
        && model.records.iter().any(|r| r.point.poc.is_some())
    {
        rows.push(Row::Time(Clock::PictureOrder));
    }
    div()
        .id("source-interleave")
        .flex_none()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(4.))
        .py_1()
        .children(rows.into_iter().enumerate().map(|(i, row)| {
            div()
                .id(("source-layer", i))
                .flex_none()
                .w_full()
                .h(crate::design::metrics().row + px(4.))
                .flex()
                .items_center()
                .child(
                    div()
                        .w(rems(5.2))
                        .flex_none()
                        .text_color(colors::text_secondary())
                        .child(row.label(model)),
                )
                .children(model.records.iter().enumerate().map(|(column, entry)| {
                    Column {
                        services,
                        selected,
                        row,
                        entry,
                        current: Some(column) == model.selected,
                    }
                    .cell()
                }))
        }))
}
