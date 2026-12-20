use std::borrow::Cow;

use super::*;
use rust_i18n::t;

/// The number, kind, source clock and size always refer to the same row.
/// Change column geometry from the pane's measured width, not the window.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ListColumns {
    Narrow,
    Standard,
    Wide,
}

pub(super) fn badge_width() -> gpui::Pixels {
    crate::design::metrics().small * 3.3
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(super) enum RecordClock {
    Dts,
    Pts,
    Poc,
}
impl RecordClock {
    pub(super) fn for_tab(tab: &SessionState) -> Self {
        if tab.session.format.uses_start_codes() {
            Self::Poc
        } else if tab.analysis_view == analyzer_app::AnalysisView::Timing
            && tab.session.has_decode_clock()
        {
            Self::Dts
        } else {
            Self::Pts
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Dts => "DTS ms",
            Self::Pts => "PTS ms",
            Self::Poc => "POC",
        }
    }

    pub(super) fn read(self, timing: &analyzer_app::TimingPoint) -> String {
        let time = match self {
            Self::Dts => timing.dts,
            Self::Pts => timing.pts,
            Self::Poc => return timing.poc.map_or_else(|| "—".into(), |n| n.to_string()),
        };
        time.map_or_else(
            || "—".into(),
            |us| {
                analyzer_app::format_micros(us)
                    .trim_end_matches(" ms")
                    .to_owned()
            },
        )
    }
}

impl ListColumns {
    pub(super) fn for_width(width: f32) -> Self {
        match width / crate::design::current().text_size.factor() {
            w if w >= 277. => Self::Wide,
            w if w >= 232. => Self::Standard,
            _ => Self::Narrow,
        }
    }

    fn time_width(self) -> f32 {
        match self {
            Self::Narrow => 54.,
            Self::Standard => 67.,
            Self::Wide => 80.,
        }
    }
    fn bytes_width(self) -> f32 {
        match self {
            Self::Narrow => 38.,
            Self::Standard => 48.,
            Self::Wide => 60.,
        }
    }

    pub(super) fn identity(
        self,
        disclosure: impl IntoElement,
        index: impl IntoElement,
        kind: impl IntoElement,
    ) -> gpui::Div {
        div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .items_center()
            .gap(px(2.))
            .child(disclosure)
            .child(div().min_w_0().flex_1().truncate().child(index))
            .child(
                div()
                    .flex_none()
                    .text_center()
                    .min_w(crate::design::metrics().small * 2.)
                    .child(kind),
            )
    }

    pub(super) fn metrics(self, clock: impl IntoElement, bytes: impl IntoElement) -> gpui::Div {
        let scale = crate::design::current().text_size.factor();
        let cell = |width| {
            div()
                .w(px(width) * scale)
                .flex_none()
                .text_right()
                .truncate()
        };
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(4.))
            .child(cell(self.time_width()).child(clock))
            .child(cell(self.bytes_width()).child(bytes))
    }

    pub(super) fn frame_header(self, tab: &SessionState) -> impl IntoElement {
        let m = crate::design::metrics();
        div()
            .flex_none()
            .w_full()
            .h(m.row - px(3.))
            .pl(px(6.))
            .pr(px(4.))
            .border_b_1()
            .border_color(colors::border())
            .flex()
            .items_center()
            .gap(px(4.))
            .text_size(m.small - px(1.))
            .text_color(colors::text_secondary())
            .whitespace_nowrap()
            .child(self.identity(
                div().w(m.icon + px(2.)).flex_none(),
                t!("records_number"),
                t!("records_type"),
            ))
            .child(self.metrics(RecordClock::for_tab(tab).label(), t!("locate_bytes")))
    }
}

/// Markers follow original frame IDs, not the filtered row number or the
/// extra keyframe included by the exporter.
pub(super) fn frame_marker(tab: &SessionState, index: usize) -> Option<Cow<'static, str>> {
    let (first, last) = tab.frame_range()?;
    match (first == index, last == index) {
        (true, true) => Some(t!("records_range")),
        (true, false) => Some(t!("records_start")),
        (false, true) => Some(t!("records_end")),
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
    div()
        .w(crate::design::metrics().icon + px(2.))
        .flex_none()
        .when(count > 0, |el| {
            el.child(
                crate::components::outline::disclosure(("expand", row), expanded)
                    .tooltip(move |w, cx| {
                        Tooltip::new(
                            t!(
                                "records_children",
                                kind = count,
                                count = if expanded {
                                    t!("records_collapse")
                                } else {
                                    t!("dep_expand")
                                }
                            )
                            .into_owned(),
                        )
                        .build(w, cx)
                    })
                    .on_click(move |_, w, cx| {
                        cx.stop_propagation();
                        services.dispatch(command.clone(), Some(w), cx);
                    }),
            )
        })
}
