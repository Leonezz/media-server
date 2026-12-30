//! A playable recording needs a random access point in its selected configuration.
//! This boundary is local to movie output. Wire captures retain the received prefix.

use std::{collections::VecDeque, time::Duration};

use super::RecordingFrames;
use client_utils::sink::PlaybackTracks;
use codec_common::{
    audio::AudioConfig,
    video::{VideoCodecCommon, VideoConfig},
};
use media_core::{
    MediaFrame,
    delivery::{DeliveryPolicy, QueueLimits},
};
use mp4_adapter::{errors::Mp4AdapterResult, mux::audio_sample_duration_ns};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::errors::{ClientError, ClientResult};

struct Selection {
    config: Box<VideoConfig>,
    layer: Option<String>,
}

#[derive(Default)]
enum VideoStart {
    #[default]
    Undeclared,
    Waiting {
        selection: Option<Selection>,
        deadline: Instant,
    },
    Playing(Selection),
}

impl VideoStart {
    fn selection(&self) -> Option<&Selection> {
        match self {
            Self::Playing(track)
            | Self::Waiting {
                selection: Some(track),
                ..
            } => Some(track),
            _ => None,
        }
    }

    fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Waiting { deadline, .. } => Some(*deadline),
            _ => None,
        }
    }

    fn wait(&mut self, selection: Option<Selection>, now: Instant) {
        // Replacement headers cannot postpone an existing deadline.
        let deadline = self
            .deadline()
            .unwrap_or(now + DeliveryPolicy::DEFAULT_RECOVERY_TIMEOUT);
        *self = Self::Waiting {
            selection,
            deadline,
        };
    }
}

#[derive(Default)]
pub(super) struct RecordingStats {
    pub negotiated: Option<PlaybackTracks>,
    pub frames: u64,
    pub skipped_video: u64,
    pub skipped_audio: u64,
    pub first_video_pts_ns: Option<u64>,
    pub unreferenced_video_config: bool,
}

struct RecordingStart {
    video: VideoStart,
    audio_config: Option<Box<AudioConfig>>,
    audio: VecDeque<MediaFrame>,
    bytes: usize,
    limits: QueueLimits,
    video_cut: Option<u64>,
    stats: RecordingStats,
}

impl RecordingStart {
    fn new() -> Self {
        Self {
            video: VideoStart::default(),
            audio_config: None,
            audio: VecDeque::new(),
            bytes: 0,
            limits: DeliveryPolicy::ordered().limits(),
            video_cut: None,
            stats: RecordingStats::default(),
        }
    }

    fn missing_start(&self) -> ClientError {
        ClientError::MissingRandomAccess {
            skipped: self.stats.skipped_video,
        }
    }

    fn pop_audio(&mut self) -> Option<MediaFrame> {
        let frame = self.audio.pop_front()?;
        self.bytes -= frame.retained_bytes();
        Some(frame)
    }

    fn hold_audio(&mut self, frame: MediaFrame) -> ClientResult<()> {
        let size = frame.retained_bytes();
        if size > self.limits.max_bytes() {
            return Err(self.missing_start());
        }
        let pts = frame.get_presentation_timestamp_ns();
        while self.audio.len() >= self.limits.max_frames()
            || self.bytes > self.limits.max_bytes() - size
            || self.audio.front().is_some_and(|old| {
                Duration::from_nanos(pts.saturating_sub(old.get_presentation_timestamp_ns()))
                    > self.limits.max_age()
            })
        {
            self.pop_audio();
            self.stats.skipped_audio += 1;
        }
        self.bytes += size;
        self.audio.push_back(frame);
        Ok(())
    }

    fn write_audio(
        &mut self,
        frame: &MediaFrame,
        write: &mut impl FnMut(&MediaFrame) -> Mp4AdapterResult<()>,
    ) -> ClientResult<()> {
        if let Some(pts) = self.video_cut
            && let MediaFrame::Audio {
                frame_info,
                payload,
            } = frame
            && frame_info.timestamp_nano < pts
        {
            // dOps retains the original pre-skip. The audio descriptor may
            // arrive after the first video sample, even for a negotiated pair.
            let priming = match self.audio_config.as_deref() {
                Some(AudioConfig::Opus(c)) => (u64::from(c.pre_skip) * 1_000_000_000)
                    .div_ceil(u64::from(codec_opus::OPUS_SAMPLE_RATE_HZ)),
                _ => 0,
            };
            let floor = pts.saturating_sub(priming);
            if frame_info.timestamp_nano < floor {
                let duration = match self.audio_config.as_deref() {
                    Some(config) => audio_sample_duration_ns(config, frame_info, payload)?,
                    None => frame_info.duration_nano.map_or(0, |d| d.get()),
                };
                if duration <= floor - frame_info.timestamp_nano {
                    self.stats.skipped_audio += 1;
                    return Ok(());
                }
            }
        }
        write(frame)?;
        self.stats.frames += 1;
        Ok(())
    }

    fn finish(mut self, cancelled: bool) -> ClientResult<RecordingStats> {
        if self.video.deadline().is_some() && !cancelled {
            if self.stats.first_video_pts_ns.is_none() {
                return Err(self.missing_start());
            }
            self.stats.unreferenced_video_config = true;
        }
        Ok(self.stats)
    }

    fn push(
        &mut self,
        frame: MediaFrame,
        now: Instant,
        write: &mut impl FnMut(&MediaFrame) -> Mp4AdapterResult<()>,
    ) -> ClientResult<()> {
        if self
            .video
            .deadline()
            .is_some_and(|deadline| now >= deadline)
        {
            return Err(self.missing_start());
        }
        match &frame {
            MediaFrame::VideoConfig {
                config, layer_id, ..
            } => {
                if let Some(current) = self.video.selection() {
                    if current.layer != *layer_id {
                        return Ok(());
                    }
                    if current.config.same_decoder_config(config) {
                        return Ok(());
                    }
                }
                write(&frame)?;
                self.video.wait(
                    Some(Selection {
                        config: config.clone(),
                        layer: layer_id.clone(),
                    }),
                    now,
                );
            }
            MediaFrame::Video { frame_info, .. } => {
                let Some(track) = self.video.selection() else {
                    self.video.wait(None, now);
                    self.stats.skipped_video += 1;
                    return Ok(());
                };
                if track.layer != frame_info.layer_id {
                    self.stats.skipped_video += 1;
                    return Ok(());
                }
                if VideoCodecCommon::from(track.config.as_ref()) != frame_info.codec_id {
                    return Err(self.missing_start());
                }
                if let VideoStart::Waiting { selection, .. } = &mut self.video {
                    if !frame.is_video_key_frame() {
                        self.stats.skipped_video += 1;
                        return Ok(());
                    }
                    self.video = VideoStart::Playing(selection.take().expect("selected video"));
                    if self.stats.first_video_pts_ns.is_none() {
                        let pts = frame.get_presentation_timestamp_ns();
                        self.stats.first_video_pts_ns = Some(pts);
                        if self.stats.skipped_video != 0 {
                            self.video_cut = Some(pts);
                        }
                        while let Some(held) = self.pop_audio() {
                            self.write_audio(&held, write)?;
                        }
                    }
                }
                write(&frame)?;
                self.stats.frames += 1;
            }
            MediaFrame::AudioConfig { config, .. } => {
                if self
                    .audio_config
                    .as_deref()
                    .is_some_and(|old| !old.same_stream_config(config))
                {
                    self.stats.skipped_audio += self.audio.len() as u64;
                    self.audio.clear();
                    self.bytes = 0;
                }
                write(&frame)?;
                self.audio_config = Some(config.clone());
            }
            MediaFrame::Audio { .. }
                if self.video.deadline().is_some() && self.stats.first_video_pts_ns.is_none() =>
            {
                self.hold_audio(frame)?;
            }
            MediaFrame::Audio { .. } => self.write_audio(&frame, write)?,
            MediaFrame::Metadata { .. } => write(&frame)?,
        }
        Ok(())
    }
}

use super::super::recording::{TrackSelection, recording_start};

pub(super) struct RecordingInput {
    rx: RecordingFrames,
    first: Option<ClientResult<MediaFrame>>,
    pub tracks: Option<PlaybackTracks>,
}

impl RecordingInput {
    pub fn open(mut rx: RecordingFrames, selection: TrackSelection) -> Self {
        let (first, tracks) = recording_start(&mut rx, selection);
        Self { rx, first, tracks }
    }

    pub fn write_frames(
        mut self,
        stop: &CancellationToken,
        mut write: impl FnMut(&MediaFrame) -> Mp4AdapterResult<()>,
    ) -> ClientResult<RecordingStats> {
        // This runs in the existing blocking file worker. A silent video track
        // must still hit the same deadline as a busy stream of dependent frames.
        let mut start = RecordingStart::new();
        start.stats.negotiated = self.tracks;
        let Some(first) = self.first.transpose()? else {
            return Ok(start.stats);
        };
        let now = Instant::now();
        if self.tracks.is_some_and(|t| t.video) {
            start.video.wait(None, now);
        }
        start.push(first, now, &mut write)?;
        let rt = tokio::runtime::Handle::current();
        loop {
            let frame = if let Some(deadline) = start.video.deadline() {
                rt.block_on(async { tokio::time::timeout_at(deadline, self.rx.recv()).await })
                    .map_err(|_| start.missing_start())?
            } else {
                self.rx.next()
            };
            let Some(frame) = frame.transpose()? else {
                break;
            };
            start.push(frame, Instant::now(), &mut write)?;
        }
        start.finish(stop.is_cancelled())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{
            AudioCodecCommon, AudioFrameInfo, ChannelLayout, OpusConfig, SampleFormat, SampleRate,
        },
        video::{VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig},
    };
    use tokio::sync::watch;

    fn header(width: u32) -> MediaFrame {
        MediaFrame::VideoConfig {
            config: Box::new(VideoConfig::Vp8(Vp8VideoConfig {
                width: Some(width),
                height: Some(180),
                ..Default::default()
            })),
            timestamp_nano: 0,
            layer_id: Some("h".into()),
        }
    }

    fn video(ms: u64, sync: bool) -> MediaFrame {
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                if sync {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                },
                MediaFrameTimestamp::with_timestamp_ms(ms),
            )
            .with_layer(Some("h".into())),
            payload: VideoFrameUnit::Vp8 {
                frame: if sync {
                    Bytes::from_static(&[0x30, 0, 0, 0x9d, 1, 0x2a, 0x40, 1, 0xb4, 0, 0])
                } else {
                    Bytes::from_static(&[0x51, 0, 0, 0x55, 0x66])
                },
            },
        }
    }

    fn audio(ms: u64) -> MediaFrame {
        let mut frame_info = AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::CodedFrames,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            ms * 1_000_000,
        );
        frame_info.duration_nano = std::num::NonZeroU64::new(20_000_000);
        MediaFrame::Audio {
            frame_info,
            payload: Bytes::from_static(&[0xf8, 0xff, 0xfe]),
        }
    }

    fn opus_header(pre_skip: u16) -> MediaFrame {
        MediaFrame::audio_config(
            0,
            AudioConfig::Opus(OpusConfig {
                pre_skip,
                ..Default::default()
            }),
        )
        .unwrap()
    }

    #[test]
    fn the_same_audio_packet_straddles_the_cut_whichever_track_arrives_first() {
        let now = Instant::now();
        for (pre_skip, expected) in [(0, vec![100]), (312, vec![80, 100])] {
            for audio_first in [true, false] {
                for explicit_duration in [true, false] {
                    let mut start = RecordingStart::new();
                    let mut accepted = Vec::new();
                    let mut write = |frame: &MediaFrame| {
                        if matches!(frame, MediaFrame::Audio { .. }) {
                            accepted.push(frame.get_presentation_timestamp_ms());
                        }
                        Ok(())
                    };
                    start.push(header(320), now, &mut write).unwrap();
                    start.push(video(40, false), now, &mut write).unwrap();
                    if !audio_first {
                        start.push(video(100, true), now, &mut write).unwrap();
                    }
                    start.push(opus_header(pre_skip), now, &mut write).unwrap();
                    for t in [0, 80] {
                        let mut packet = audio(t);
                        if !explicit_duration
                            && let MediaFrame::Audio { frame_info, .. } = &mut packet
                        {
                            frame_info.duration_nano = None;
                        }
                        start.push(packet, now, &mut write).unwrap();
                    }
                    if audio_first {
                        start.push(video(100, true), now, &mut write).unwrap();
                    }
                    start.push(audio(100), now, &mut write).unwrap();
                    assert_eq!(
                        accepted, expected,
                        "audio_first={audio_first}, explicit={explicit_duration}"
                    );
                    assert_eq!(start.stats.skipped_audio, 3 - expected.len() as u64);
                }
            }
        }
    }

    #[tokio::test]
    async fn negotiated_video_prevents_early_audio_only_init_and_missing_video_is_an_error() {
        use crate::cli::FileOutputFormat;
        use crate::pipeline::{SinkCompletion, sinks::recording::publish_recordings};
        use mp4_adapter::demux::{Mp4DemuxConfig, Mp4Demuxer};
        let dir = tempfile::tempdir().unwrap();
        for (selected, arrives) in [(true, true), (true, false), (false, false)] {
            let path = dir.path().join(format!("track-{selected}-{arrives}.m4s"));
            let (selection, rx) = watch::channel(None);
            let stop = CancellationToken::new();
            let sink = super::super::spawn_movie_sink(
                path.clone(),
                FileOutputFormat::Fmp4,
                stop.clone(),
                Some(rx),
            );
            selection.send_replace(Some(PlaybackTracks {
                video: selected,
                audio: true,
            }));
            sink.tx.send(opus_header(0)).await.unwrap();
            for ms in (0..2500).step_by(20) {
                sink.tx.send(audio(ms)).await.unwrap();
            }
            if arrives {
                sink.tx.send(header(320)).await.unwrap();
                sink.tx.send(video(2500, true)).await.unwrap();
            }
            drop(sink.tx);
            let result = sink.task.await.unwrap();
            if selected && !arrives {
                assert!(matches!(
                    result,
                    Err(ClientError::MissingRandomAccess { .. })
                ));
                assert!(!path.exists());
                continue;
            }
            let SinkCompletion::Prepared(staged, _) = result.unwrap() else {
                panic!("expected recording")
            };
            publish_recordings(vec![staged], &stop).unwrap();
            let mut demux = Mp4Demuxer::open(
                std::fs::File::open(path).unwrap(),
                Mp4DemuxConfig::default(),
            )
            .unwrap();
            let (mut v, mut a) = (0, 0);
            while let Some(frame) = demux.next_frame().unwrap() {
                match frame {
                    MediaFrame::Video { .. } => v += 1,
                    MediaFrame::Audio { .. } => a += 1,
                    _ => {}
                }
            }
            assert_eq!((v, a), (u32::from(arrives), 125));
        }
    }

    #[tokio::test]
    async fn a_negotiated_late_audio_config_survives_several_video_keyframes() {
        use crate::cli::FileOutputFormat;
        use crate::pipeline::{SinkCompletion, sinks::recording::publish_recordings};
        use mp4_adapter::demux::{Mp4DemuxConfig, Mp4Demuxer};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("late-audio.m4s");
        let (selection, rx) = watch::channel(None);
        let stop = CancellationToken::new();
        let sink = super::super::spawn_movie_sink(
            path.clone(),
            FileOutputFormat::Fmp4,
            stop.clone(),
            Some(rx),
        );
        selection.send_replace(Some(PlaybackTracks {
            video: true,
            audio: true,
        }));
        sink.tx.send(header(320)).await.unwrap();
        for ms in (0..=5000).step_by(1000) {
            sink.tx.send(video(ms, true)).await.unwrap();
        }
        sink.tx.send(opus_header(0)).await.unwrap();
        sink.tx.send(audio(5320)).await.unwrap();
        drop(sink.tx);
        let SinkCompletion::Prepared(staged, report) = sink.task.await.unwrap().unwrap() else {
            panic!("expected recording")
        };
        assert_eq!(report.frames_consumed, 7);
        let detail = report.detail.unwrap();
        assert_eq!(detail["audio_samples"], 1);
        assert_eq!(detail["video_samples"], 6);
        assert_eq!(detail["partial"], false);
        publish_recordings(vec![staged], &stop).unwrap();
        let mut demux = Mp4Demuxer::open(
            std::fs::File::open(path).unwrap(),
            Mp4DemuxConfig::default(),
        )
        .unwrap();
        let mut audio_pts = Vec::new();
        while let Some(frame) = demux.next_frame().unwrap() {
            if matches!(frame, MediaFrame::Audio { .. }) {
                audio_pts.push(frame.get_presentation_timestamp_ms());
            }
        }
        assert_eq!(audio_pts, [5320]);
    }

    #[tokio::test]
    async fn selected_but_silent_audio_is_not_reported_as_a_complete_pair() {
        use crate::cli::FileOutputFormat;
        use crate::pipeline::SinkCompletion;
        let dir = tempfile::tempdir().unwrap();
        for format in [FileOutputFormat::Mp4, FileOutputFormat::Fmp4] {
            let (_selection, rx) = watch::channel(Some(PlaybackTracks {
                video: true,
                audio: true,
            }));
            let sink = super::super::spawn_movie_sink(
                dir.path().join("silent.mp4"),
                format,
                CancellationToken::new(),
                Some(rx),
            );
            sink.tx.send(header(320)).await.unwrap();
            sink.tx.send(video(0, true)).await.unwrap();
            drop(sink.tx);
            let SinkCompletion::Prepared(_staged, report) = sink.task.await.unwrap().unwrap()
            else {
                panic!("expected recording")
            };
            assert_eq!(report.frames_consumed, 1);
            let detail = report.detail.unwrap();
            assert_eq!(detail["negotiated_tracks"]["audio"], true);
            assert_eq!(detail["partial"], true);
            assert_eq!(detail["audio_samples"], 0);
            assert_eq!(detail["video_samples"], 1);
        }
    }

    #[tokio::test]
    async fn unused_replacement_config_does_not_discard_an_existing_movie_prefix() {
        use crate::pipeline::{SinkCompletion, sinks::recording::publish_recordings};
        use mp4_adapter::demux::{Mp4DemuxConfig, Mp4Demuxer};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prefix.mp4");
        let stop = CancellationToken::new();
        let sink = super::super::spawn_mp4_file_sink(path.clone(), stop.clone());
        for frame in [
            header(320),
            video(0, true),
            video(40, false),
            header(640),
            video(80, false),
        ] {
            sink.tx.send(frame).await.unwrap();
        }
        drop(sink.tx);
        let SinkCompletion::Prepared(staged, report) = sink.task.await.unwrap().unwrap() else {
            panic!("expected recording")
        };
        assert_eq!(report.frames_consumed, 2);
        let detail = report.detail.unwrap();
        assert_eq!(detail["unreferenced_video_config"], true);
        assert_eq!(detail["skipped_video_samples"], 1);
        publish_recordings(vec![staged], &stop).unwrap();
        let mut demux = Mp4Demuxer::open(
            std::fs::File::open(path).unwrap(),
            Mp4DemuxConfig::default(),
        )
        .unwrap();
        let mut times = vec![];
        while let Some(frame) = demux.next_frame().unwrap() {
            if let Some(t) = frame.coded_video_timing() {
                times.push((t.dts_ns, t.keyframe));
            }
        }
        assert_eq!(times, [(0, true), (40_000_000, false)]);
    }

    #[test]
    fn only_a_matching_configured_sync_sample_can_start_or_restart_video() {
        let now = Instant::now();
        for gop in [1, 15, 60] {
            let mut start = RecordingStart::new();
            let mut accepted = vec![];
            let mut write = |frame: &MediaFrame| {
                if let Some(sample) = frame.coded_video_timing() {
                    accepted.push((sample.dts_ns, sample.keyframe));
                }
                Ok(())
            };
            start.push(video(0, true), now, &mut write).unwrap();
            start.push(header(320), now, &mut write).unwrap();
            start
                .push(
                    video(0, true).with_video_layer(Some("low".into())),
                    now,
                    &mut write,
                )
                .unwrap();
            for i in 1..=gop {
                start.push(video(i, i == gop), now, &mut write).unwrap();
            }
            start.push(header(320), now, &mut write).unwrap();
            start.push(video(61, false), now, &mut write).unwrap();
            start.push(header(640), now, &mut write).unwrap();
            start.push(video(62, false), now, &mut write).unwrap();
            start.push(video(63, true), now, &mut write).unwrap();
            assert_eq!(
                accepted,
                vec![
                    (gop * 1_000_000, true),
                    (61_000_000, false),
                    (63_000_000, true)
                ]
            );
            assert_eq!(start.stats.skipped_video, gop + 2);
            assert_eq!(start.stats.first_video_pts_ns, Some(gop * 1_000_000));
        }
    }

    #[test]
    fn audio_only_flows_immediately_and_late_video_join_preserves_opus_priming() {
        let now = Instant::now();
        let mut start = RecordingStart::new();
        let mut audio_pts = vec![];
        let mut write = |frame: &MediaFrame| {
            if matches!(frame, MediaFrame::Audio { .. }) {
                audio_pts.push(frame.get_presentation_timestamp_ms());
            }
            Ok(())
        };
        start.push(audio(0), now, &mut write).unwrap();
        assert_eq!(start.stats.frames, 1);
        start.push(header(320), now, &mut write).unwrap();
        start.push(video(20, false), now, &mut write).unwrap();
        let config = AudioConfig::Opus(OpusConfig {
            pre_skip: 312,
            ..Default::default()
        });
        start
            .push(
                MediaFrame::audio_config(0, config).unwrap(),
                now,
                &mut write,
            )
            .unwrap();
        for ms in (20..=120).step_by(20) {
            start.push(audio(ms), now, &mut write).unwrap();
        }
        start.push(video(100, true), now, &mut write).unwrap();
        assert_eq!(audio_pts, [0, 80, 100, 120]);
        assert_eq!(start.stats.skipped_audio, 3);
        assert_eq!(start.bytes, 0);
    }

    #[test]
    fn repeated_headers_cannot_postpone_start_and_audio_wait_is_bounded() {
        let mut start = RecordingStart::new();
        start.limits = QueueLimits::new(3, 4096, Duration::from_secs(1)).unwrap();
        let now = Instant::now();
        let mut write = |_: &MediaFrame| Ok(());
        start.push(header(320), now, &mut write).unwrap();
        for n in 0..100 {
            start.push(audio(20 * n), now, &mut write).unwrap();
        }
        assert_eq!(start.audio.len(), 3);
        assert!(start.bytes <= 4096);
        start
            .push(header(640), now + Duration::from_secs(4), &mut write)
            .unwrap();
        let error = start
            .push(
                video(5000, true),
                now + DeliveryPolicy::DEFAULT_RECOVERY_TIMEOUT,
                &mut write,
            )
            .unwrap_err();
        assert!(matches!(error, ClientError::MissingRandomAccess { .. }));
    }

    #[tokio::test]
    async fn no_sync_sample_leaves_the_existing_recording_untouched() {
        let dir = tempfile::tempdir().unwrap();
        for (name, spawn) in [
            (
                "movie.mp4",
                super::super::spawn_mp4_file_sink as fn(_, _) -> crate::pipeline::MediaSinkHandle,
            ),
            ("movie.m4s", super::super::spawn_fmp4_sink),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, b"previous").unwrap();
            let sink = spawn(path.clone(), CancellationToken::new());
            sink.tx.send(header(320)).await.unwrap();
            sink.tx.send(video(10, false)).await.unwrap();
            drop(sink.tx);
            assert!(matches!(
                sink.task.await.unwrap(),
                Err(ClientError::MissingRandomAccess { skipped: 1 })
            ));
            assert_eq!(std::fs::read(&path).unwrap(), b"previous");
        }
    }
}
