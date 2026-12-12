extern crate gpui_kit as gpui;

mod actions;
mod components;
mod layout;
mod panels;
mod presenters;
mod slots;
mod stores;
mod theme;

use std::path::PathBuf;

use gpui::{App, Bounds, Focusable, WindowBounds, WindowOptions, prelude::*, px, size};
use gpui_kit::component::theme::{Theme, ThemeMode};

use crate::{layout::AnalyzerWorkbench, presenters::PresenterRegistry};

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let paths: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();

    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            PresenterRegistry::install_defaults(cx);
            Theme::change(ThemeMode::Dark, None, cx);
            theme::apply_yams_theme(cx);
            actions::register_keybindings(cx);

            cx.spawn(async move |cx| {
                let batch = cx
                    .background_executor()
                    .spawn(async move { analyzer_runtime::initial_sessions(paths) })
                    .await;
                for error in batch.errors {
                    tracing::error!("Failed to open {error}");
                }
                let initial_sessions = batch.sessions;
                cx.update(move |cx| {
                    let bounds = Bounds::centered(None, size(px(1440.), px(900.)), cx);
                    gpui_kit::open_window(
                        WindowOptions {
                            window_bounds: Some(WindowBounds::Windowed(bounds)),
                            ..Default::default()
                        },
                        cx,
                        |window, cx| {
                            let view =
                                cx.new(|cx| AnalyzerWorkbench::new(initial_sessions, window, cx));
                            let focus = view.read(cx).focus_handle(cx);
                            window.focus(&focus, cx);
                            view
                        },
                    )
                    .detach_and_log_err(cx);
                    cx.activate(true);
                });
            })
            .detach();
        });
}
