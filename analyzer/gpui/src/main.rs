extern crate gpui_kit as gpui;

mod actions;
#[cfg(feature = "diagnostics")]
mod diagnostics;
use analyzer_gpui::{components, design, interaction};
mod layout;
mod platform;
mod presenters;
mod stores;
mod views;
mod widgets;

use std::path::PathBuf;

use gpui::{App, Bounds, Focusable, WindowBounds, WindowOptions, prelude::*, px, size};

use crate::{layout::AnalyzerWindow, presenters::PresenterRegistry};

fn main() {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--version")
    {
        println!("YAMS Analyzer {}", platform::update::VERSION);
        return;
    }
    use tracing_subscriber::{EnvFilter, Layer, filter::filter_fn, prelude::*};
    let logging = tracing_subscriber::fmt::layer().with_filter(EnvFilter::from_default_env());
    let subscriber = tracing_subscriber::registry().with(logging);
    #[cfg(feature = "diagnostics")]
    let profiler = diagnostics::Recorder::default();
    #[cfg(feature = "diagnostics")]
    let subscriber = subscriber.with(profiler.layer());
    subscriber
        .with(filter_fn(observability::allow_transport_log))
        .init();

    let paths: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();

    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            #[cfg(feature = "diagnostics")]
            profiler.install(cx);
            PresenterRegistry::install_defaults(cx);
            design::Appearance::default().apply(cx);
            actions::register_keybindings(cx);
            cx.on_action(|_: &actions::Quit, cx| cx.quit());

            let bounds = Bounds::centered(None, size(px(1440.), px(900.)), cx);
            gpui_kit::open_window(
                WindowOptions {
                    app_id: Some("cc.zhuwenq.yams-analyzer".into()),
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    let view = cx.new(|cx| AnalyzerWindow::new(paths, window, cx));
                    window.focus(&view.read(cx).focus_handle(cx), cx);
                    view
                },
            )
            .detach_and_log_err(cx);
            cx.activate(true);
        });
}
