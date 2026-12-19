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

use gpui::{App, Div, ParentElement as _, Styled as _, div, prelude::FluentBuilder};
use rust_i18n::t;

use crate::{
    components::segmented,
    design::colors,
    platform::language::{Language, LanguageSettings, Preference},
};

/// Keep both language names readable even if the current locale is unfamiliar.
fn language_picker(cx: &App) -> Div {
    let settings = cx.global::<LanguageSettings>();
    let control = segmented(
        "analyzer-language",
        t!("language_label"),
        settings.preference,
        &[
            (t!("language_system"), Preference::System),
            (
                t!("language_zh"),
                Preference::Fixed(Language::SimplifiedChinese),
            ),
            (t!("language_en"), Preference::Fixed(Language::English)),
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
                    .child(t!("language_temporary")),
            )
        })
}
