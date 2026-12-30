pub mod flv;
mod ivf;
pub mod mp4;
pub(crate) mod pacing;
pub mod protocol;
mod stdin;
pub mod synthetic;
mod ts;

use client_utils::sink::PlaybackTracks;
pub(crate) use ivf::IvfInput;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::{
    cli::{FileInputFormat, GlobalOpts, Mp4TrackChoice, PaceMode},
    errors::{ClientError, ClientResult},
    pipeline::MediaSourceHandle,
};

/// Shared local input options for push and pipe. Track selection and keys belong to MP4.
pub(crate) struct FileSource {
    pub format: FileInputFormat,
    pub ivf: Option<IvfInput>,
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
        let (selection, tracks) = (needs_selection && self.format == FileInputFormat::Mp4)
            .then(|| watch::channel(None))
            .unzip();
        let source = match self.format {
            FileInputFormat::Flv => {
                flv::spawn_flv_source(self.input, self.loop_input, self.pace, cancel)
            }
            FileInputFormat::Mp4 => {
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
            FileInputFormat::Ivf => {
                let plan = self.ivf.ok_or_else(|| {
                    ClientError::InvalidArgument(
                        "IVF requires --ivf-pts-as-dts <LAST_DURATION_TICKS> because it carries only PTS".into(),
                    )
                })?;
                if mp4_options {
                    return Err(ClientError::InvalidArgument(
                        "IVF input does not accept MP4 track IDs or CENC keys".into(),
                    ));
                }
                ivf::spawn_ivf_source(self.input, self.loop_input, self.pace, plan, cancel).await
            }
            FileInputFormat::Ts => {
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
