use analyzer_tui::{AnalysisView, Error, Source};
use clap::{Args, ValueEnum};

mod replay;

use crate::{InputArgs, ProbeError, capture::CaptureArgs};

#[derive(Args)]
pub(super) struct Request {
    #[command(flatten)]
    input: InputArgs,
    /// Start at a zero-based record ID.
    #[arg(long)]
    record: Option<u32>,
    /// Select the initial workspace view.
    #[arg(long, value_enum)]
    view: Option<View>,
    #[command(flatten, next_help_heading = "Live URL options")]
    connection: CaptureArgs,
}

#[derive(Clone, Copy, ValueEnum)]
enum View {
    Overview,
    Timing,
    Bitstream,
    Video,
    Audio,
}

impl Request {
    fn source(self) -> Result<Source, ProbeError> {
        if let Some(path) = &self.input.file
            && let Some(url) = path.to_str().filter(|s| s.contains("://"))
        {
            if self.input.init.is_some()
                || self.record.is_some()
                || self.input.vvc_operating_point.is_some()
                || self.input.av2_operating_point.is_some()
                || self.input.av2_complete_stream
            {
                return Err(ProbeError::Usage(
                    "--init, --record, --vvc-operating-point, --av2-operating-point and --av2-complete-stream require a recording",
                ));
            }
            let mut options = self.connection.options();
            let (protocol, _) = analyzer_live::resolve_protocol(url, options.protocol)?;
            options.validate_protocol(protocol)?;
            options.protocol = Some(protocol);
            return Ok(Source::Live {
                url: url.to_owned(),
                options,
            });
        }
        if self.connection.specified() {
            return Err(ProbeError::Usage("capture options require a live URL"));
        }
        if self.input.demo {
            return Ok(Source::Demo);
        }
        Ok(Source::File {
            options: self.input.options(),
            path: self
                .input
                .file
                .ok_or(ProbeError::Usage("tui requires FILE, URL or --demo"))?,
            init: self.input.init,
        })
    }

    pub(super) fn run(self, strict: bool) -> Result<(), ProbeError> {
        if strict {
            return Err(ProbeError::Usage(
                "--require-complete requires a report command",
            ));
        }
        let view = self.view.map(|view| match view {
            View::Overview => AnalysisView::Overview,
            View::Timing => AnalysisView::Timing,
            View::Bitstream => AnalysisView::Bitstream,
            View::Video => AnalysisView::Video,
            View::Audio => AnalysisView::Audio,
        });
        let record = self.record;
        #[cfg(feature = "deep-analysis")]
        let playback = analyzer_decode::playback();
        #[cfg(not(feature = "deep-analysis"))]
        let playback = analyzer_playback::Playback::default();
        analyzer_tui::run(self.source()?, record, view, playback, replay::recipe).map_err(|error| {
            match error {
                Error::Analyze(source) => ProbeError::Analyze(source),
                Error::Capture(source) => ProbeError::Capture(source),
                Error::Invalid(reason) => ProbeError::Usage(reason),
                other => ProbeError::Terminal(other),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::{Cli, Command};

    fn request(args: &[&str]) -> Request {
        let Command::Tui(request) = Cli::try_parse_from(
            ["yams-probe", "tui"]
                .into_iter()
                .chain(args.iter().copied()),
        )
        .unwrap()
        .command
        else {
            panic!("expected interactive command")
        };
        request
    }

    #[test]
    fn live_protocol_selection_is_shared_and_local_inputs_reject_capture_only_flags() {
        let url = "https://user:PRIVATE@localhost/a.flv?sig=PRIVATE";
        let err = request(&[url]).run(false).unwrap_err();
        assert!(matches!(
            err,
            ProbeError::Capture(analyzer_live::LiveCaptureError::ProtocolRequired)
        ));
        assert!(!err.public_message().contains("PRIVATE"));
        for invalid in [
            &["--demo", "--max-bytes", "8"][..],
            &["clip.mp4", "--strip-transport"],
            &["clip.mp4", "--delivery", "ordered"],
            &[url, "--protocol", "httpflv", "--delivery", "live"],
            &[url, "--record", "1"],
            &[url, "--init", "init.mp4"],
            &[url, "--vvc-operating-point", "0:0"],
            &[url, "--av2-complete-stream"],
            &["clip.mp4", "--protocol", "httpflv"],
        ] {
            assert_eq!(request(invalid).run(false).unwrap_err().status(), 2);
        }
        let args = request(&[
            url,
            "--protocol",
            "httpflv",
            "--strip-transport",
            "--max-records",
            "19",
            "--max-bytes",
            "2048",
        ]);
        let Source::Live { options, .. } = args.source().unwrap() else {
            panic!("expected live source")
        };
        assert!(options.strip_transport);
        assert_eq!(options.limits.max_records, 19);
        assert_eq!(options.limits.max_bytes, 2048);
        assert_eq!(options.protocol.unwrap().id.as_str(), "httpflv");
        assert_eq!(options.delivery, analyzer_live::CaptureDelivery::Ordered);
        let Source::Live { options, .. } =
            request(&["rtsp://localhost/stream", "--delivery", "live"])
                .source()
                .unwrap()
        else {
            panic!("expected RTSP")
        };
        assert_eq!(options.delivery, analyzer_live::CaptureDelivery::Live);
        let Source::Live { options, .. } =
            request(&["rtmp://localhost/app/stream"]).source().unwrap()
        else {
            panic!("expected RTMP")
        };
        assert_eq!(options.protocol.unwrap().id.as_str(), "rtmp");
    }

    #[test]
    fn validates_input_and_report_flags_before_opening_a_terminal() {
        assert_eq!(request(&[]).run(false).unwrap_err().status(), 2);
        assert_eq!(request(&["--demo"]).run(true).unwrap_err().status(), 2);
        assert!(Cli::try_parse_from(["yams-probe", "tui", "a.mp4", "--demo"]).is_err());
        assert!(Cli::try_parse_from(["yams-probe", "tui", "--init", "a.mp4"]).is_err());
        let args = request(&[
            "a.m4s", "--init", "init.mp4", "--record", "0", "--view", "timing",
        ]);
        assert_eq!(args.record, Some(0));
        assert!(matches!(
            args.source().unwrap(),
            Source::File { init: Some(_), .. }
        ));
        assert!(matches!(
            request(&["--demo"]).source().unwrap(),
            Source::Demo
        ));
        assert_eq!(ProbeError::Terminal(Error::Interrupted).status(), 130);
    }
}
