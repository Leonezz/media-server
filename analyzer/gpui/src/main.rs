extern crate gpui_kit as gpui;

rust_i18n::i18n!("../app/resources", fallback = "en");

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

use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};
use yams_diagnostics::{Diagnostic, DiagnosticReport, reason};

use gpui::{App, Bounds, Focusable, WindowBounds, WindowOptions, prelude::*, px, size};

use crate::{layout::AnalyzerWindow, presenters::PresenterRegistry};

// Desktop composition. Each consumer creates an independent cursor from this
// immutable list. A build without decoders can supply Playback::default().
fn playback() -> analyzer_playback::Playback {
    let playback = analyzer_decode::playback();
    #[cfg(all(target_os = "macos", feature = "hardware-video"))]
    let playback = playback.with_display(analyzer_videotoolbox::create);
    #[cfg(all(
        feature = "gstreamer-video",
        any(target_os = "linux", target_os = "windows")
    ))]
    let playback = playback.with_display(analyzer_gstreamer::create);
    playback
}

fn main() -> ExitCode {
    let option = std::env::args_os().nth(1);
    if option.as_deref().and_then(|s| s.to_str()) == Some("--version") {
        let result = writeln!(
            io::stdout().lock(),
            "YAMS Analyzer {}",
            platform::update::VERSION
        );
        if let Err(error) = result {
            let report = DiagnosticReport::capture(&error)
                .with_fallback(error.diagnostic_or("analyzer.output"));
            let _ = writeln!(
                io::stderr().lock(),
                "Could not write Analyzer information ({report})"
            );
            return ExitCode::FAILURE;
        }
        return ExitCode::SUCCESS;
    }
    use tracing_subscriber::{EnvFilter, Layer, filter::filter_fn, prelude::*};
    let logging = tracing_subscriber::fmt::layer()
        .log_internal_errors(false)
        .with_filter(observability::env_filter_or(|| EnvFilter::new("error")));
    let subscriber = tracing_subscriber::registry().with(logging);
    #[cfg(feature = "diagnostics")]
    let profiler = diagnostics::Recorder::default();
    #[cfg(feature = "diagnostics")]
    let subscriber = subscriber.with(profiler.layer());
    if let Err(error) = subscriber
        .with(filter_fn(observability::allow_transport_log))
        .try_init()
    {
        let report = DiagnosticReport::capture(&error).with_fallback(reason!("logger.subscriber"));
        let _ = writeln!(
            io::stderr().lock(),
            "Could not initialize logging ({report})"
        );
    }

    let paths: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();

    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        // The single workbench owns all tabs and jobs. A later Dock launch must
        // start a fresh window, even on platforms that normally keep the app alive.
        .with_quit_mode(gpui::QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            platform::language::LanguageSettings::init(cx);
            #[cfg(feature = "diagnostics")]
            profiler.install(cx);
            PresenterRegistry::install_defaults(cx);
            platform::preferences::DesktopSettings::init(cx);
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
    ExitCode::SUCCESS
}
