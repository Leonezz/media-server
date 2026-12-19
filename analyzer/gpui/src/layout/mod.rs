pub(crate) mod export_dialog;
mod filter_bar;
mod live_bar;
mod locate;
mod opening;
mod status_bar;
mod system;
mod top_bar;
mod workbench;

pub use opening::AnalyzerWindow;

use analyzer_app::{messages::Language, tr};
use gpui::{App, Div, ParentElement as _, Styled as _, div, prelude::FluentBuilder};

use crate::{
    components::segmented,
    design::colors,
    platform::language::{LanguageSettings, Preference},
};

/// Keep both language names readable even if the current locale is unfamiliar.
fn language_picker(cx: &App) -> Div {
    let settings = cx.global::<LanguageSettings>();
    let control = segmented(
        "analyzer-language",
        tr!(language_label),
        settings.preference,
        &[
            (tr!(language_system), Preference::System),
            (
                tr!(language_zh),
                Preference::Fixed(Language::SimplifiedChinese),
            ),
            (tr!(language_en), Preference::Fixed(Language::English)),
        ],
        |choice, _, cx| LanguageSettings::change(choice, cx),
    );
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(control)
        .when(settings.temporary, |row| {
            row.child(
                div()
                    .text_xs()
                    .text_color(colors::warning())
                    .child(tr!(language_temporary)),
            )
        })
}
