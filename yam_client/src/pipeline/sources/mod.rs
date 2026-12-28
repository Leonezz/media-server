pub mod flv;
pub mod mp4;
pub(crate) mod pacing;
pub mod protocol;
pub mod synthetic;
mod ts;

use tokio_util::sync::CancellationToken;

use crate::{
    cli::{FileInputFormat, GlobalOpts, PaceMode},
    errors::{ClientError, ClientResult},
    pipeline::MediaSourceHandle,
};

/// Shared local input options for push and pipe. Track IDs and keys belong to MP4.
pub(crate) struct FileSource {
    pub format: FileInputFormat,
    pub input: String,
    pub loop_input: bool,
    pub pace: PaceMode,
    pub video_track: Option<u32>,
    pub audio_track: Option<u32>,
}

impl FileSource {
    pub fn spawn(
        self,
        global: &GlobalOpts,
        cancel: CancellationToken,
    ) -> ClientResult<MediaSourceHandle> {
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
            FileInputFormat::Ts => {
                if self.video_track.is_some()
                    || self.audio_track.is_some()
                    || !global.cenc_keys.is_empty()
                {
                    return Err(ClientError::InvalidArgument(
                        "MPEG-TS input does not accept MP4 track IDs or CENC keys".into(),
                    ));
                }
                ts::spawn_ts_source(self.input, self.loop_input, self.pace, cancel)
            }
        }
    }
}
