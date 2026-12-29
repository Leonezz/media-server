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
    ffi::OsString,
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

#[derive(Default)]
struct Launch {
    paths: Vec<PathBuf>,
    options: analyzer_inputs::InputOptions,
}

impl Launch {
    fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Self, String> {
        let mut launch = Self::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            if arg == "--" {
                launch.paths.extend(args.map(PathBuf::from));
                break;
            }
            if arg == "--av2-complete-stream" {
                if launch.options.av2_complete_stream() {
                    return Err("--av2-complete-stream may only be specified once".into());
                }
                launch.options = launch.options.with_av2_complete_stream();
                continue;
            }
            let name = arg.to_str().and_then(|s| s.split('=').next());
            let (option, syntax) = match name {
                Some("--vvc-operating-point") => ("--vvc-operating-point", "OLS:HTID"),
                Some("--av2-operating-point") => ("--av2-operating-point", "X:OPS:INDEX"),
                _ => {
                    if arg.as_encoded_bytes().starts_with(b"--") {
                        return Err(
                            "Unknown option. Use -- before a file name starting with --".into()
                        );
                    }
                    launch.paths.push(arg.into());
                    continue;
                }
            };
            let value = if arg == option {
                args.next().and_then(|v| v.into_string().ok())
            } else {
                arg.to_str()
                    .and_then(|s| s.split_once('='))
                    .map(|(_, v)| v.to_owned())
            }
            .ok_or_else(|| format!("expected {option} {syntax}"))?;
            if option == "--av2-operating-point" {
                if launch.options.av2_operating_point().is_some() {
                    return Err("--av2-operating-point may only be specified once".into());
                }
                let point = analyzer_inputs::InputOptions::parse_av2_operating_point(&value)
                    .map_err(|error| error.public_message())?;
                launch.options = launch.options.with_av2_operating_point(point);
            } else {
                if launch.options.vvc_operating_point().is_some() {
                    return Err("--vvc-operating-point may only be specified once".into());
                }
                let point = analyzer_inputs::InputOptions::parse_vvc_operating_point(&value)
                    .map_err(|error| error.public_message())?;
                launch.options = launch.options.with_vvc_operating_point(point);
            }
        }
        if launch.options.av2_operating_point().is_some() {
            if launch.options.vvc_operating_point().is_some() {
                return Err("--av2-operating-point conflicts with --vvc-operating-point".into());
            }
            if launch.paths.is_empty() {
                return Err(
                    "--av2-operating-point requires an AV2 Annex B, AV02 IVF or AV2 MP4 file"
                        .into(),
                );
            }
        }
        if launch.options.vvc_operating_point().is_some() && launch.paths.is_empty() {
            return Err("--vvc-operating-point requires an Annex B VVC file".into());
        }
        if launch.options.av2_complete_stream() {
            if launch.options.vvc_operating_point().is_some() {
                return Err("--av2-complete-stream conflicts with --vvc-operating-point".into());
            }
            if launch.paths.is_empty() {
                return Err(
                    "--av2-complete-stream requires an AV2 Annex B, AV02 IVF or AV2 MP4 file"
                        .into(),
                );
            }
        }
        Ok(launch)
    }
}

fn main() -> ExitCode {
    let option = std::env::args_os().nth(1);
    let option = option.as_deref().and_then(|s| s.to_str());
    if matches!(option, Some("--version" | "--help" | "-h")) {
        let result = if option == Some("--version") {
            writeln!(
                io::stdout().lock(),
                "YAMS Analyzer {}",
                platform::update::VERSION
            )
        } else {
            writeln!(
                io::stdout().lock(),
                "Usage: yams-analyzer [--vvc-operating-point OLS:HTID] [--av2-operating-point X:OPS:INDEX] [--av2-complete-stream] [--] [FILE ...]\n\nSelect the output layer set and highest TemporalId for Annex B VVC files.\nSelect one AV2 operating point for AV2 Annex B, AV02 IVF or AV2 MP4. Supply the initialization and a media segment together for a split recording. X=31 selects a global set. AV2 and VVC options are mutually exclusive.\nUse --av2-complete-stream to release pending pictures at the end of complete AV2 Annex B, AV02 IVF or AV2 MP4 files."
            )
        };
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

    let launch = match Launch::parse(std::env::args_os().skip(1)) {
        Ok(launch) => launch,
        Err(message) => {
            let _ = writeln!(io::stderr().lock(), "{message}");
            return ExitCode::from(2);
        }
    };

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
                    let view = cx.new(|cx| AnalyzerWindow::new(launch, window, cx));
                    window.focus(&view.read(cx).focus_handle(cx), cx);
                    view
                },
            )
            .detach_and_log_err(cx);
            cx.activate(true);
        });
    ExitCode::SUCCESS
}
