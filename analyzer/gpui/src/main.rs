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

use analyzer_core::AnalysisSession;
use analyzer_decode::build_decodable_demo_flv_bytes;
use gpui::{App, Bounds, Focusable, WindowBounds, WindowOptions, prelude::*, px, size};
use gpui_kit::component::theme::{Theme, ThemeMode};

use crate::{layout::AnalyzerWorkbench, presenters::PresenterRegistry};

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let paths: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();

    let mut sessions = Vec::new();
    for path in paths {
        match AnalysisSession::open_file(&path) {
            Ok(session) => {
                let title = session.name.clone();
                sessions.push((title, Some(path), session));
            }
            Err(err) => {
                tracing::error!(?path, "failed to open stream: {err}");
                eprintln!("Failed to open {}: {err}", path.display());
            }
        }
    }

    if sessions.is_empty() {
        let demo_session =
            AnalysisSession::from_bytes("demo.flv", build_decodable_demo_flv_bytes(), None)
                .expect("built-in demo stream loads");
        sessions.push(("demo.flv (built-in)".to_owned(), None, demo_session));
    }

    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            PresenterRegistry::install_defaults(cx);
            Theme::change(ThemeMode::Dark, None, cx);
            theme::apply_yams_theme(cx);
            actions::register_keybindings(cx);

            let bounds = Bounds::centered(None, size(px(1440.), px(900.)), cx);
            let initial_sessions = sessions;
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let view = cx.new(|cx| AnalyzerWorkbench::new(initial_sessions, window, cx));
                    let focus = view.read(cx).focus_handle(cx);
                    window.focus(&focus, cx);
                    view
                },
            )
            .detach_and_log_err(cx);
            cx.activate(true);
        });
}
