//! The same diagnostic actions are offered from the overview, time inspector
//! and failed video decode. All targets come from the active source index.
use analyzer_app::SessionState;
use analyzer_core::FrameId;
use gpui::{Div, ParentElement, Styled, div, prelude::FluentBuilder as _};
use gpui_kit::component::{Sizable as _, button::Button};

use crate::{design::colors, stores::AppServices};

pub fn frame_actions(services: &AppServices, tab: &SessionState, frame: FrameId) -> Div {
    div().flex().flex_wrap().items_center().gap_1().children(
        tab.evidence_actions(frame)
            .into_iter()
            .enumerate()
            .map(|(index, action)| {
                let svc = services.clone();
                Button::new((
                    gpui::SharedString::from(format!("frame-{}-evidence", frame.0)),
                    index,
                ))
                .xsmall()
                .outline()
                .label(action.label)
                .on_click(move |_, w, cx| svc.dispatch(action.command.clone(), Some(w), cx))
            }),
    )
}

pub fn frame_issue(services: &AppServices, tab: &SessionState, frame: FrameId) -> Div {
    let issue = tab
        .session
        .frame_diagnostics(frame)
        .find(|d| d.code == "DTS_ROLLBACK");
    div()
        .w_full()
        .px_4()
        .py_3()
        .flex()
        .flex_col()
        .gap_2()
        .bg(colors::bg_surface())
        .text_xs()
        .text_color(colors::text_secondary())
        .when_some(issue, |el, d| {
            el.child(div().text_color(colors::warning()).child(d.detail.clone()))
        })
        .child(frame_actions(services, tab, frame))
}
