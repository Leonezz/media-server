mod av2;
pub mod flv;
mod ivf;
pub mod mp4;
pub(crate) mod pacing;
pub mod protocol;
mod raw;
mod stdin;
pub mod synthetic;
mod ts;

use client_utils::sink::PlaybackTracks;
use std::{num::NonZeroU64, path::Path};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::{
    cli::{FileInputFormat, FileOutputFormat, FrameRate, GlobalOpts, Mp4TrackChoice, PaceMode},
    errors::{ClientError, ClientResult},
    pipeline::MediaSourceHandle,
};

fn invalid(message: &'static str) -> ClientError {
    ClientError::InvalidArgument(message.into())
}

pub(crate) enum Destination<'a> {
    File(FileOutputFormat),
    Push(&'a crate::target::Endpoint),
}

/// Parsed together so a source cannot accidentally borrow a different clock.
pub(crate) struct FileInput(Kind);

enum Kind {
    Flv,
    Mp4,
    Ts,
    Ivf(ivf::IvfInput),
    Raw(raw::Plan),
}

impl FileInput {
    /// An omitted format would otherwise fall through to FLV or synthetic media.
    pub(crate) fn check_options(
        flag: &'static str,
        format: Option<FileInputFormat>,
        path: Option<&str>,
        rate: Option<FrameRate>,
        ivf: Option<NonZeroU64>,
    ) -> ClientResult<()> {
        if format.is_none()
            && let Some(ext) = path.and_then(|file| Path::new(file).extension())
        {
            let hint = match ext.to_ascii_lowercase().to_str() {
                Some("ivf") => Some("ivf --ivf-pts-as-dts <LAST_DURATION_TICKS>"),
                Some("vvc" | "h266" | "266") => Some("vvc --input-rate <NUM[/DEN]>"),
                Some("av2" | "obu") => Some("av2 --input-rate <NUM[/DEN]>"),
                _ => None,
            };
            if let Some(hint) = hint {
                return Err(ClientError::InvalidArgument(format!(
                    "elementary video files require {flag} {hint}"
                )));
            }
        }
        if ivf.is_some() && format != Some(FileInputFormat::Ivf) {
            return Err(ClientError::InvalidArgument(format!(
                "--ivf-pts-as-dts requires {flag} ivf"
            )));
        }
        if rate.is_some() && !matches!(format, Some(FileInputFormat::Vvc | FileInputFormat::Av2)) {
            return Err(ClientError::InvalidArgument(format!(
                "--input-rate requires {flag} vvc or {flag} av2"
            )));
        }
        if matches!(
            format,
            Some(FileInputFormat::Ivf | FileInputFormat::Vvc | FileInputFormat::Av2)
        ) && path.is_none_or(|p| p.is_empty() || p == "-" || p.contains("://"))
        {
            return Err(invalid(
                "IVF, VVC and AV2 inputs require --input with a local regular file",
            ));
        }
        Ok(())
    }

    pub(crate) fn plan<'a>(
        format: FileInputFormat,
        rate: Option<FrameRate>,
        ivf: Option<NonZeroU64>,
        destinations: impl Iterator<Item = Destination<'a>>,
    ) -> ClientResult<Self> {
        Ok(Self(match format {
            FileInputFormat::Flv => Kind::Flv,
            FileInputFormat::Mp4 => Kind::Mp4,
            FileInputFormat::Ts => Kind::Ts,
            FileInputFormat::Ivf => Kind::Ivf(ivf::IvfInput {
                last_duration: ivf.ok_or_else(||invalid("IVF requires --ivf-pts-as-dts <LAST_DURATION_TICKS> because it carries only PTS"))?,
                outputs: av2::Outputs::plan(destinations)?,
            }),
            FileInputFormat::Vvc | FileInputFormat::Av2 => {
                let rate = rate.ok_or_else(||invalid("VVC and AV2 elementary files require --input-rate <NUM[/DEN]>"))?;
                Kind::Raw(if format==FileInputFormat::Vvc {
                    raw::Plan::vvc(rate,destinations)?
                }else{
                    raw::Plan::av2(rate,av2::Outputs::plan(destinations)?)
                })
            }
        }))
    }
}

/// Shared local input options for push and pipe. Track selection and keys belong to MP4.
pub(crate) struct FileSource {
    pub plan: FileInput,
    pub input: String,
    pub loop_input: bool,
    pub pace: PaceMode,
    pub video_track: Option<Mp4TrackChoice>,
    pub audio_track: Option<Mp4TrackChoice>,
}

impl FileSource {
    pub async fn spawn(
        self,
        global: &GlobalOpts,
        cancel: CancellationToken,
        needs_selection: bool,
    ) -> ClientResult<(
        MediaSourceHandle,
        Option<watch::Receiver<Option<PlaybackTracks>>>,
    )> {
        let mp4_options = self.video_track.is_some()
            || self.audio_track.is_some()
            || !global.cenc_keys.is_empty();
        let (selection, tracks) = (needs_selection && matches!(self.plan.0, Kind::Mp4))
            .then(|| watch::channel(None))
            .unzip();
        let source = match self.plan.0 {
            Kind::Flv => flv::spawn_flv_source(self.input, self.loop_input, self.pace, cancel),
            Kind::Mp4 => {
                let mut cenc_keys = mp4_adapter::cenc::CencKeyRing::default();
                for key in &global.cenc_keys {
                    cenc_keys.insert(key.clone());
                }
                mp4::spawn_mp4_source_with_selection(
                    mp4::Mp4SourceConfig {
                        input: self.input,
                        loop_input: self.loop_input,
                        pace: self.pace,
                        video_track: self.video_track,
                        audio_track: self.audio_track,
                        cenc_keys,
                        include_subtitles: global.pull_subtitles,
                    },
                    cancel,
                    selection,
                )
            }
            Kind::Ivf(plan) => {
                if mp4_options {
                    return Err(ClientError::InvalidArgument(
                        "IVF input does not accept MP4 track IDs or CENC keys".into(),
                    ));
                }
                ivf::spawn_ivf_source(self.input, self.loop_input, self.pace, plan, cancel).await
            }
            Kind::Raw(plan) => {
                if mp4_options {
                    return Err(invalid(
                        "elementary video input does not accept MP4 track IDs or CENC keys",
                    ));
                }
                plan.spawn(self.input, self.loop_input, self.pace, cancel)
                    .await
            }
            Kind::Ts => {
                if mp4_options {
                    return Err(ClientError::InvalidArgument(
                        "MPEG-TS input does not accept MP4 track IDs or CENC keys".into(),
                    ));
                }
                ts::spawn_ts_source(self.input, self.loop_input, self.pace, cancel)
            }
        }?;
        Ok((source, tracks))
    }
}
