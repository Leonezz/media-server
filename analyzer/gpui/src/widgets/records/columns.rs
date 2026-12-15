use super::*;

/// The leftmost disclosure, frame number, type and PTS fit even in a 220 px dock.
/// Additional columns depend on the record list, not the entire window.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ListColumns {
    Narrow,
    Codec,
    Size,
    Full,
}

pub(super) fn badge_width() -> gpui::Pixels {
    px(44.) * crate::design::current().text_size.factor()
}

impl ListColumns {
    pub(super) fn for_width(width: f32) -> Self {
        match width / crate::design::current().text_size.factor() {
            w if w >= 464. => Self::Full,
            w if w >= 368. => Self::Size,
            w if w >= 292. => Self::Codec,
            _ => Self::Narrow,
        }
    }

    pub(super) fn tab(self, title: &'static str, count: usize) -> Tab {
        Tab::new()
            .label(title)
            .aria_label(format!("{title} ({count})"))
            .when(self == Self::Full, |t| {
                t.suffix(
                    div()
                        .text_size(px(11.) * crate::design::current().text_size.factor())
                        .text_color(colors::text_secondary())
                        .child(count.to_string()),
                )
            })
            .tooltip(move |window, cx| Tooltip::new(format!("{count} {title}")).build(window, cx))
    }

    pub(super) fn identity(
        self,
        disclosure: impl IntoElement,
        index: impl IntoElement,
        kind: impl IntoElement,
        codec: impl IntoElement,
    ) -> gpui::Div {
        div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .items_center()
            .gap(px(4.))
            .child(disclosure)
            .child(
                div()
                    .w(px(54.) * crate::design::current().text_size.factor())
                    .flex_none()
                    .truncate()
                    .child(index),
            )
            .child(div().w(badge_width()).flex_none().text_center().child(kind))
            .when(self != Self::Narrow, |el| {
                el.child(div().min_w_0().truncate().child(codec))
            })
    }

    pub(super) fn metrics(
        self,
        dts: impl IntoElement,
        pts: impl IntoElement,
        bytes: impl IntoElement,
    ) -> gpui::Div {
        let cell = |width| {
            div()
                .w(px(width) * crate::design::current().text_size.factor())
                .flex_none()
                .text_right()
                .truncate()
        };
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(4.))
            .when(self == Self::Full, |el| el.child(cell(80.).child(dts)))
            .child(cell(76.).child(pts))
            .when(matches!(self, Self::Size | Self::Full), |el| {
                el.child(cell(72.).child(bytes))
            })
    }

    pub(super) fn frame_header(self) -> impl IntoElement {
        div()
            .flex_none()
            .w_full()
            .h(px(23.) * crate::design::current().text_size.factor())
            .pl(px(6.))
            .pr(px(4.))
            .border_b_1()
            .border_color(colors::border())
            .flex()
            .items_center()
            .gap(px(4.))
            .text_size(px(11.) * crate::design::current().text_size.factor())
            .text_color(colors::text_secondary())
            .whitespace_nowrap()
            .child(self.identity(div().w(px(28.)).flex_none(), "Frame", "Type", "Codec"))
            .child(self.metrics("DTS (ms)", "PTS (ms)", "Bytes"))
    }
}

/// Markers follow original frame IDs, not the filtered row number or the
/// extra keyframe included by the exporter.
pub(super) fn frame_marker(tab: &SessionState, index: usize) -> Option<&'static str> {
    let (first, last) = tab.frame_range()?;
    match (first == index, last == index) {
        (true, true) => Some("Start + end"),
        (true, false) => Some("Start"),
        (false, true) => Some("End"),
        (false, false) => None,
    }
}

pub(super) fn disclosure(
    row: usize,
    count: usize,
    expanded: bool,
    services: AppServices,
    command: AppCommand,
) -> impl IntoElement {
    div().w(px(28.)).flex_none().when(count > 0, |el| {
        el.child(
            div()
                .id(("expand", row))
                .w_full()
                .truncate()
                .text_size(px(11.) * crate::design::current().text_size.factor())
                .text_center()
                .text_color(if expanded {
                    colors::text_primary()
                } else {
                    colors::text_secondary()
                })
                .rounded_sm()
                .hover(|s| {
                    s.bg(colors::border_bright())
                        .text_color(colors::text_primary())
                })
                .cursor_pointer()
                .tooltip(move |window, cx| {
                    let action = if expanded { "Collapse" } else { "Expand" };
                    Tooltip::new(format!("{action} {count} items")).build(window, cx)
                })
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    services.dispatch(command.clone(), Some(window), cx);
                })
                .child(format!("{}{count}", if expanded { "▾" } else { "▸" })),
        )
    })
}
