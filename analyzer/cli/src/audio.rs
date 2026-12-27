//! Audio analysis uses per-channel sample indices throughout. Time windows
//! use the presentation clock and never mix separate track epochs.
#[cfg(feature = "deep-analysis")]
pub(crate) mod decode;

use std::path::PathBuf;

use analyzer_core::AnalysisSession;
use clap::{Args, ValueEnum};

use crate::{
    InputArgs, ProbeError,
    output::Report,
    selection::{Clock, Page, Time},
};

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq)]
pub enum Operation {
    /// Measure channel levels and list decoder analysis regions.
    Frame,
    /// Read one measured sample and list regions covering its local time.
    Sample,
    /// List the signed min and max of each waveform bin.
    Waveform,
    /// Inspect a frame spectrum, or the selected spectrogram column with --window.
    Spectrum,
    /// List quantized dBFS columns for one channel.
    Spectrogram,
    /// Save a continuous native float PCM interval to a new WAVE file.
    Wav,
}

fn parse_window(value: &str) -> Result<u32, &'static str> {
    match value.parse::<Time>()?.0 {
        1_000_000 => Ok(1),
        5_000_000 => Ok(5),
        10_000_000 => Ok(10),
        30_000_000 => Ok(30),
        _ => Err("expected --window 1s, 5s, 10s or 30s"),
    }
}

#[derive(Args)]
pub struct Request {
    #[arg(value_enum)]
    pub operation: Operation,
    /// E-AC-3 independent programme ID within the selected track (0 to 7).
    #[arg(long)]
    pub program: Option<u8>,
    /// Render the selected programme's dependent speakers and replacements.
    #[arg(long, requires = "program")]
    pub with_dependents: bool,
    #[arg(long)]
    pub track: Option<u32>,
    /// Global audio record ID. For wav, disambiguate the packet containing --from.
    #[arg(long, visible_alias = "frame", group = "audio_target")]
    pub record: Option<u32>,
    /// Nearest audio access unit on the selected clock.
    #[arg(long, group = "audio_target", allow_hyphen_values = true)]
    pub time: Option<Time>,
    #[arg(long, requires = "time", value_enum)]
    pub clock: Option<Clock>,
    /// Zero-based channel. Defaults to all for frame and the first for measurements.
    #[arg(long)]
    pub channel: Option<usize>,
    /// Zero-based per-channel sample index within the selected audio access unit.
    #[arg(long)]
    pub sample: Option<usize>,
    /// Center a 1s, 5s, 10s or 30s window on the selected record.
    #[arg(long, value_parser=parse_window)]
    pub window: Option<u32>,
    /// Include decoder-native coefficient or sample sequences in region rows.
    #[arg(long)]
    pub series: bool,
    /// Inclusive PTS start for WAV export.
    #[arg(
        long,
        allow_hyphen_values = true,
        requires = "to",
        conflicts_with = "time"
    )]
    pub from: Option<Time>,
    /// Exclusive PTS end for WAV export, up to 30 seconds after --from.
    #[arg(long, allow_hyphen_values = true, requires = "from")]
    pub to: Option<Time>,
    #[arg(short, long, value_name = "FILE.wav")]
    pub output: Option<PathBuf>,
    #[command(flatten)]
    pub page: Page,
}

impl Request {
    pub fn validate(&self) -> Result<(), ProbeError> {
        use Operation::*;
        let op = self.operation;
        if op == Wav {
            if self.output.is_none() || self.from.zip(self.to).is_none() {
                return Err(ProbeError::Usage("wav requires --from, --to and --output"));
            }
            validate_interval(self.from, self.to)?;
            if self.channel.is_some() || self.page.cursor != 0 || self.page.limit != 100 {
                return Err(ProbeError::Usage(
                    "wav exports all channels and has no pages",
                ));
            }
        } else if self.from.is_some() || self.to.is_some() || self.output.is_some() {
            return Err(ProbeError::Usage(
                "--from, --to and --output apply only to wav",
            ));
        } else if self.record.is_none() && self.time.is_none() {
            return Err(ProbeError::Usage("select --record or --time"));
        }
        if (op == Sample) != self.sample.is_some() {
            return Err(ProbeError::Usage("only audio sample requires --sample"));
        }
        if (self.window.is_some() && !matches!(op, Waveform | Spectrogram | Spectrum))
            || (self.series && !matches!(op, Frame | Sample))
        {
            return Err(ProbeError::Usage(
                "option does not apply to this audio operation",
            ));
        }
        if !cfg!(feature = "deep-analysis") {
            return Err(ProbeError::Unavailable(
                "audio decoding is not built, enable the deep-analysis feature",
            ));
        }
        Ok(())
    }

    pub fn run(&self, _s: &AnalysisSession, _input: &InputArgs) -> Result<Report, ProbeError> {
        self.validate()?;
        #[cfg(feature = "deep-analysis")]
        {
            decode::run(self, _s, _input)
        }
        #[cfg(not(feature = "deep-analysis"))]
        Err(ProbeError::Unavailable("audio decoding is not built"))
    }
}

pub fn validate_interval(
    from: Option<Time>,
    to: Option<Time>,
) -> Result<std::ops::Range<i64>, ProbeError> {
    let Some((from, to)) = from.zip(to) else {
        return Err(ProbeError::Usage("specify --from and --to"));
    };
    if from.0 >= to.0 || from.0.abs_diff(to.0) > 30_000_000 {
        return Err(ProbeError::Usage(
            "select a nonempty interval of at most 30 seconds",
        ));
    }
    Ok(from.0..to.0)
}
