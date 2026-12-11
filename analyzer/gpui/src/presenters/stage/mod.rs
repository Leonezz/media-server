pub mod audio;
pub mod config;
pub mod flow;
pub mod signaling;
pub mod telemetry;
pub mod video;

pub use audio::AudioStagePresenter;
pub use config::ConfigStagePresenter;
pub use flow::FlowStagePresenter;
pub use signaling::SignalingStagePresenter;
pub use telemetry::TelemetryStagePresenter;
pub use video::VideoStagePresenter;

use analyzer_core::SummarySection;
use gpui::{IntoElement, ParentElement, Styled, div};

use crate::{components::KeyValueRow, theme::colors};

pub(super) fn render_summary_section(sec: &SummarySection) -> impl IntoElement {
    div()
        .p_3()
        .rounded_md()
        .bg(colors::bg_panel())
        .border_1()
        .border_color(colors::border())
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .text_xs()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(colors::text_secondary())
                .child(sec.title.clone()),
        )
        .child(
            div().flex().flex_wrap().gap_2().children(
                sec.rows
                    .iter()
                    .map(|r| KeyValueRow::new(format!("{}:", r.key), r.value.clone())),
            ),
        )
}
