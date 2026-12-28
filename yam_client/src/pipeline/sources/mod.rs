pub mod flv;
mod ivf;
pub mod mp4;
pub(crate) mod pacing;
pub mod protocol;
pub mod synthetic;
mod ts;

pub(crate) use ivf::IvfInput;
use tokio_util::sync::CancellationToken;

use crate::{
    cli::{FileInputFormat, GlobalOpts, PaceMode},
    errors::{ClientError, ClientResult},
    pipeline::MediaSourceHandle,
};

/// Shared local input options for push and pipe. Track IDs and keys belong to MP4.
pub(crate) struct FileSource {
    pub format: FileInputFormat,
    pub ivf: Option<IvfInput>,
    pub input: String,
    pub loop_input: bool,
    pub pace: PaceMode,
    pub video_track: Option<u32>,
    pub audio_track: Option<u32>,
}

impl FileSource {
    pub async fn spawn(
        self,
        global: &GlobalOpts,
        cancel: CancellationToken,
    ) -> ClientResult<MediaSourceHandle> {
        let mp4_options = self.video_track.is_some()
            || self.audio_track.is_some()
            || !global.cenc_keys.is_empty();
        match self.format {
            FileInputFormat::Flv => {
                flv::spawn_flv_source(self.input, self.loop_input, self.pace, cancel)
            }
            FileInputFormat::Mp4 => {
                let mut cenc_keys = mp4_adapter::cenc::CencKeyRing::default();
                for key in &global.cenc_keys {
                    cenc_keys.insert(key.clone());
                }
                mp4::spawn_mp4_source(
                    mp4::Mp4SourceConfig {
                        input: self.input,
                        loop_input: self.loop_input,
                        pace: self.pace,
                        video_track_id: self.video_track,
                        audio_track_id: self.audio_track,
                        cenc_keys,
                        include_subtitles: global.pull_subtitles,
                    },
                    cancel,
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
        }
    }
}
