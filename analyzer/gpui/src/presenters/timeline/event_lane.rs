use analyzer_app::AppCommand;
use analyzer_core::EventPinKind;
use gpui::{
    AnyElement, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement as _,
    Styled, Window, div, px,
};

use crate::{
    components::StatusBadge,
    presenters::timeline::{TimelineLaneContext, TimelineLanePresenter},
    slots::LaneHeightSpec,
};

pub struct EventPinsLane;

impl TimelineLanePresenter for EventPinsLane {
    fn key(&self) -> &'static str {
        "event_pins"
    }

    fn height(&self) -> LaneHeightSpec {
        LaneHeightSpec::Fixed(px(20.))
    }

    fn is_visible(&self, ctx: &TimelineLaneContext<'_>) -> bool {
        !ctx.tab.timeline_model.event_markers.is_empty()
    }

    fn render(&self, ctx: &TimelineLaneContext<'_>, _window: &mut Window) -> AnyElement {
        div()
            .size_full()
            .flex()
            .items_center()
            .gap_1()
            .overflow_hidden()
            .children(
                ctx.tab
                    .timeline_model
                    .event_markers
                    .iter()
                    .enumerate()
                    .take(16)
                    .map(|(idx, pin)| {
                        let anchor = pin.anchor;
                        let svc = ctx.services.clone();
                        let badge = match pin.kind {
                            EventPinKind::Config => {
                                StatusBadge::new(format!("◆ {}", pin.label)).config()
                            }
                            EventPinKind::Signaling | EventPinKind::Script => {
                                StatusBadge::new(format!("◆ {}", pin.label)).accent()
                            }
                            EventPinKind::Warning => {
                                StatusBadge::new(format!("▲ {}", pin.label)).warn()
                            }
                            EventPinKind::Error => {
                                StatusBadge::new(format!("● {}", pin.label)).danger()
                            }
                        };
                        div()
                            .id(("tl-pin", idx))
                            .cursor_pointer()
                            .on_click(move |_ev, window, cx| {
                                svc.dispatch(AppCommand::SelectAnchor(anchor), Some(window), cx);
                            })
                            .child(badge)
                    }),
            )
            .into_any_element()
    }
}
