//! Prepare both tracks against a single origin. The buffers and their cursors
//! advance only after all boxes, including the final data offsets, encode.
use std::num::NonZeroU32;

use bytes::{Bytes, BytesMut};
use codec_common::video::VideoCodecCommon;
use mp4_formats::{
    boxes::{
        Av2SampleEntryKind, EditBox, SampleFlags, TfhdFlags, TrackFragmentBox,
        TrackFragmentDecodeTimeBox, TrackFragmentHeaderBox, TrackRunBox, TrunSample,
        cenc::{
            SampleAuxiliaryInformationOffsetsBox, SampleAuxiliaryInformationSizesBox,
            SampleEncryptionBox, SampleEncryptionEntry, SampleEncryptionSubsample,
        },
    },
    fourcc::FourCC,
    header::FullBoxHeader,
};

use super::{
    BufferedDuration, BufferedSample, Mp4MuxStats, MuxAudioConfig, MuxVideoConfig, PendingSample,
    Track, TrackSelection, VIDEO_TIMESCALE, VideoComposition,
    boxes::{InitEdits, PreparedTraf, build_fragmented_init_segment, encode_fmp4_fragment},
    timing::{
        AudioEdit, Cadence, SampleTimings, compute_sample_timings, edit_box, presentation_delay,
        rescale_ns_to_ticks, rescale_signed_ns_to_ticks, rescale_ticks_to_ns,
    },
};
use crate::{
    av2::SequenceConstraint,
    cenc::{
        CencIvState, CencProtectionConfig, CencVideoParams, build_video_subsamples, encrypt_sample,
    },
    cmaf::{CmafTrackSpan, CmafTrackSpans},
    errors::{Mp4AdapterError, Mp4AdapterResult},
};

pub(crate) enum InitKind {
    Fmp4(Av2SampleEntryKind),
    Segmented(super::SegmentProfile, Av2SampleEntryKind),
}

pub(crate) struct PreparedInit {
    pub(crate) bytes: Bytes,
    video_id: Option<u32>,
    audio_id: Option<u32>,
    offsets: DecodeOffsets,
}

/// Cursors and cuts use the common decode clock. Track intervals follow
/// each written tfdt, composition offsets and the frozen init edits.
#[derive(Clone, Copy, Default)]
struct DecodeOffsets {
    video: i64,
    audio: i64,
    video_edit: PresentationEdit,
    audio_edit: PresentationEdit,
}

/// The segmenter's edits are one optional empty lead and one media edit.
/// Freeze the same mapping used by the init, in ticks of the selected track.
#[derive(Clone, Copy, Default)]
struct PresentationEdit {
    delay: u64,
    media_time: i64,
    duration: Option<u64>,
}

impl PresentationEdit {
    fn from_init(
        edit: Option<&EditBox>,
        movie_scale: NonZeroU32,
        timescale: u32,
    ) -> Mp4AdapterResult<Self> {
        let Some(list) = edit.and_then(|e| e.elst.as_ref()) else {
            return Ok(Self::default());
        };
        let (delay, media) = match list.entries.as_slice() {
            [media] => (0, media),
            [empty, media] if empty.media_time == -1 => (empty.segment_duration, media),
            _ => {
                return Err(Mp4AdapterError::InvalidFragment(
                    "unexpected mux edit list".into(),
                ));
            }
        };
        let scale = |ticks: u64| {
            let from = u128::from(movie_scale.get());
            u64::try_from((u128::from(ticks) * u128::from(timescale) + from / 2) / from)
                .map_err(|_| Mp4AdapterError::InvalidFragment("edit time overflow".into()))
        };
        Ok(Self {
            delay: scale(delay)?,
            media_time: media.media_time,
            duration: (media.segment_duration != 0)
                .then(|| scale(media.segment_duration))
                .transpose()?,
        })
    }

    fn at(self, tfdt: u64, relative_pts: i128) -> Mp4AdapterResult<u64> {
        let ticks = i128::from(tfdt) + relative_pts - i128::from(self.media_time);
        let visible = ticks.clamp(0, i128::from(self.duration.unwrap_or(u64::MAX)));
        u64::try_from(visible + i128::from(self.delay)).map_err(|_| {
            Mp4AdapterError::InvalidFragment("edited presentation time overflow".into())
        })
    }
}

#[derive(Default)]
pub(crate) struct TrackBuffer {
    pub(super) clock: Option<super::tracks::TrackClock>,
    pub(super) next_dts_ticks: u64,
    pub(crate) samples: Vec<BufferedSample>,
}

pub(crate) struct FragmentMux {
    pub(super) kind: InitKind,
    pub(super) av2: super::av2::Av2Track,
    pub(super) av2_constraint: SequenceConstraint,
    pub(super) selection: TrackSelection,
    pub(super) payload_limit: usize,
    pub(crate) video_cfg: Option<MuxVideoConfig>,
    pub(crate) audio_cfg: Option<MuxAudioConfig>,
    video_id: Option<u32>,
    audio_id: Option<u32>,
    pub(crate) video: TrackBuffer,
    pub(crate) audio: TrackBuffer,
    pub(crate) video_cadence: Cadence,
    pub(super) audio_tail: Option<super::tracks::AudioTail>,
    pub(super) audio_edit: Option<AudioEdit>,
    offsets: DecodeOffsets,
    pub(crate) pending_bytes: usize,
    pub(crate) base_ns: Option<u64>,
    pub(crate) cenc: Option<CencProtectionConfig>,
    video_iv: Option<CencIvState>,
    audio_iv: Option<CencIvState>,
    pub(crate) stats: Mp4MuxStats,
}

#[derive(Default)]
pub(crate) struct Boundary<'a> {
    /// A validated sample may trigger the very first cut. Its peak must
    /// already fit the initialization segment produced for that cut.
    pub(crate) raised_peak: Option<&'a MuxAudioConfig>,
    next_video: Option<u64>,
    next_audio: Option<u64>,
    audio_before: Option<u64>,
    startup_prefix: Option<usize>,
}

impl<'a> Boundary<'a> {
    pub(crate) fn before(pending: &'a PendingSample) -> Self {
        let next = (!pending.sample.gap_before).then_some(pending.sample.dts_ns);
        match pending.track {
            Track::Video { .. } => Self {
                next_video: next,
                ..Self::default()
            },
            Track::Audio { .. } => Self {
                next_audio: next,
                raised_peak: pending.raised_peak.as_deref(),
                ..Self::default()
            },
        }
    }

    /// The first complete run buffered while waiting for track selection.
    pub(crate) fn startup_cut(count: usize) -> Self {
        Self {
            startup_prefix: Some(count),
            ..Self::default()
        }
    }
}

pub(crate) struct Fragment {
    pub(crate) bytes: Bytes,
    pub(crate) last_ingested_at: Option<std::time::Instant>,
    pub(crate) video_samples: usize,
    pub(crate) audio_samples: usize,
    pub(crate) tracks: CmafTrackSpans,
    pub(crate) start_ns: u64,
    pub(crate) end_ns: u64,
    video_start_ns: Option<u64>,
    audio_start_ns: Option<u64>,
}

impl Fragment {
    pub(crate) fn first_start_from(&self, floor_ns: u64) -> Option<u64> {
        [self.video_start_ns, self.audio_start_ns]
            .into_iter()
            .flatten()
            .filter(|&start| start >= floor_ns)
            .min()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TrunVersion {
    Unsigned,
    Signed,
}

impl VideoComposition {
    /// Offsets in 0..=i32::MAX leave both versions available.
    fn required_version(self, sample: &BufferedSample) -> Option<TrunVersion> {
        let offset = self.offset(sample.dts_ns, sample.pts_ns);
        if offset < 0 {
            Some(TrunVersion::Signed)
        } else if offset > i64::from(i32::MAX) {
            Some(TrunVersion::Unsigned)
        } else {
            None
        }
    }
}

impl BufferedSample {
    /// Minimum decode step and optional duration in the absence of lookahead.
    fn duration_ticks(&self, base_ns: u64) -> (u32, Option<u32>) {
        match self.duration {
            BufferedDuration::Audio(ticks) => (ticks, Some(ticks)),
            BufferedDuration::Video(duration) => {
                (1, duration.map(|d| d.ticks(base_ns, self.dts_ns)))
            }
        }
    }
}

struct TrackFragment {
    prepared: PreparedTraf,
    span: CmafTrackSpan,
    next_dts_ticks: u64,
    start_ns: u64,
    end_ns: u64,
}

impl FragmentMux {
    pub(crate) fn new(selection: TrackSelection, payload_limit: usize, kind: InitKind) -> Self {
        let (entry, av2_constraint) = match kind {
            InitKind::Fmp4(entry) => (entry, SequenceConstraint::Ordinary),
            InitKind::Segmented(super::SegmentProfile::Cmaf, entry) => {
                (entry, SequenceConstraint::Cmaf(None))
            }
            InitKind::Segmented(super::SegmentProfile::IsoffLive, entry) => {
                (entry, SequenceConstraint::Ordinary)
            }
        };
        Self {
            av2: super::av2::Av2Track::new(entry),
            av2_constraint,
            kind,
            selection,
            payload_limit,
            video_cfg: None,
            audio_cfg: None,
            video_id: None,
            audio_id: None,
            video: TrackBuffer::default(),
            audio: TrackBuffer::default(),
            video_cadence: Cadence::default(),
            audio_tail: None,
            audio_edit: None,
            offsets: DecodeOffsets::default(),
            pending_bytes: 0,
            base_ns: None,
            cenc: None,
            video_iv: None,
            audio_iv: None,
            stats: Mp4MuxStats::default(),
        }
    }

    pub(crate) fn set_cenc(&mut self, cenc: CencProtectionConfig) -> Mp4AdapterResult<()> {
        if matches!(
            self.kind,
            InitKind::Segmented(super::SegmentProfile::IsoffLive, _)
        ) {
            return Err(Mp4AdapterError::CencError(
                "CENC is not enabled for the ISO BMFF live DASH output".to_owned(),
            ));
        }
        if self.initialized() {
            return Err(Mp4AdapterError::CencError(
                "cannot change CENC configuration after init segment is emitted".to_owned(),
            ));
        }
        cenc.validate()?;
        // The AV2 track is already selected before the first sample
        // establishes its dimensions and materializes the description.
        let codec = self
            .video_cfg
            .as_ref()
            .map(|v| v.codec)
            .or_else(|| self.av2.configured().then_some(VideoCodecCommon::AV2));
        if let Some(codec) = codec
            && !matches!(codec, VideoCodecCommon::AVC | VideoCodecCommon::HEVC)
        {
            return Err(Mp4AdapterError::UnsupportedCodec(format!(
                "CENC is not supported for video codec {codec:?}"
            )));
        }
        self.video_iv = Some(CencIvState::from_config(&cenc, 0x01));
        self.audio_iv = Some(CencIvState::from_config(&cenc, 0x02));
        self.cenc = Some(cenc);
        Ok(())
    }

    pub(crate) fn initialized(&self) -> bool {
        self.video_id.is_some() || self.audio_id.is_some()
    }

    pub(crate) fn pending_samples(&self) -> usize {
        self.video.samples.len() + self.audio.samples.len()
    }

    pub(crate) fn first_ns(&self) -> Option<u64> {
        [self.video.samples.first(), self.audio.samples.first()]
            .into_iter()
            .flatten()
            .map(|s| s.dts_ns)
            .min()
    }

    /// The first video may precede buffered audio. Later video samples
    /// cannot change either track's first DTS, even during startup.
    pub(super) fn video_origin(&self, dts_ns: u64) -> u64 {
        self.base_ns.unwrap_or_else(|| match self.first_ns() {
            Some(first) if self.video.samples.is_empty() => first.min(dts_ns),
            Some(first) => first,
            None => dts_ns,
        })
    }

    pub(crate) fn span_ns(&self, dts_ns: u64) -> u64 {
        self.first_ns()
            .map_or(0, |start| dts_ns.saturating_sub(start))
    }

    /// Include previously emitted parts of a CMAF segment when planning its next cut.
    pub(crate) fn exceeds_payload_limit(&self, next: &PendingSample, prior: usize) -> bool {
        prior
            .saturating_add(self.pending_bytes)
            .saturating_add(next.sample.payload.len())
            > self.payload_limit
    }

    /// Audio starting at the next video DTS normally travels with the
    /// next sample. A hard cut must leave enough room for that sample, even
    /// when every buffered packet would otherwise stay on the new side.
    pub(crate) fn video_cut<'a>(&self, next: &'a PendingSample) -> Boundary<'a> {
        let dts = next.sample.dts_ns;
        let available = self.payload_limit.saturating_sub(next.sample.payload.len());
        if self.pending_bytes > available {
            let audio = &self.audio.samples;
            let split = audio.partition_point(|s| s.dts_ns < dts);
            let retained = audio[split..]
                .iter()
                .map(|s| s.payload.len())
                .sum::<usize>();
            if retained > available {
                return Boundary::before(next);
            }
        }
        Boundary {
            audio_before: Some(dts),
            ..Boundary::before(next)
        }
    }

    /// The segment ceiling cannot turn a known successor into a gap
    /// inside the interval that would be written without lookahead.
    pub(crate) fn video_tail_covers(&self, dts_ns: u64) -> bool {
        let Some(tail) = self.video.samples.last() else {
            return false;
        };
        if self
            .video_cadence
            .covers(dts_ns.saturating_sub(tail.dts_ns))
        {
            return true;
        }
        let base = self.video_origin(tail.dts_ns);
        let tick = |ns: u64| rescale_ns_to_ticks(ns.saturating_sub(base), VIDEO_TIMESCALE);
        let duration = tail
            .duration_ticks(base)
            .1
            .unwrap_or_else(|| self.video_cadence.step_ticks(VIDEO_TIMESCALE));
        tick(dts_ns).saturating_sub(tick(tail.dts_ns)) <= u64::from(duration)
    }

    pub(crate) fn incompatible_trun_version(&self, next: &PendingSample) -> bool {
        if !matches!(next.track, Track::Video { .. }) || self.video.samples.is_empty() {
            return false;
        }
        let Some(config) = &self.video_cfg else {
            return false;
        };
        let base = self.video_origin(next.sample.dts_ns);
        let clock = VideoComposition::new(config.codec, base);
        let Some(version) = clock.required_version(&next.sample) else {
            return false;
        };
        self.video
            .samples
            .iter()
            .any(|s| clock.required_version(s).is_some_and(|v| v != version))
    }

    pub(crate) fn should_split(
        &self,
        next: &PendingSample,
        keyframe_min_ns: Option<u64>,
        audio_target_ns: u64,
        max_duration_ns: u64,
    ) -> bool {
        let sample = &next.sample;
        if self.pending_samples() == 0 {
            return false;
        }
        // Startup may wait for a second track, but only within the same
        // hard payload budget and trun version invariants as an initialized fragment.
        if self.exceeds_payload_limit(next, 0) || self.incompatible_trun_version(next) {
            return true;
        }
        if self.waiting_for_av2() {
            return max_duration_ns > 0 && self.span_ns(sample.dts_ns) >= max_duration_ns;
        }
        if !self.ready() {
            return false;
        }
        if sample.gap_before
            || (max_duration_ns > 0 && self.span_ns(sample.dts_ns) >= max_duration_ns)
        {
            return true;
        }
        // A recording can receive a whole video segment (several GOPs)
        // before its companion's first packet. The packet carries the audio
        // edit and may precede the first video DTS. Defer only soft cuts.
        if let TrackSelection::Configured { expect_audio } = self.selection
            && !self.initialized()
            && (expect_audio || self.audio_cfg.is_some())
            && self.audio.samples.is_empty()
        {
            return false;
        }
        match next.track {
            Track::Video { .. } => {
                sample.is_sync
                    && self.video.samples.first().is_some_and(|first| {
                        keyframe_min_ns
                            .is_some_and(|min| sample.dts_ns.saturating_sub(first.dts_ns) >= min)
                    })
            }
            Track::Audio { .. } => {
                self.video_cfg.is_none() && self.span_ns(sample.dts_ns) >= audio_target_ns
            }
        }
    }

    fn init_timing(&self) -> Mp4AdapterResult<(InitEdits, DecodeOffsets)> {
        let Some(base) = self.first_ns() else {
            return Ok(Default::default());
        };
        let video_start = self.video.samples.iter().map(|s| s.pts_ns).min();
        let audio_dts = self.audio.samples.first().map_or(base, |s| s.dts_ns);
        let audio_start = i128::from(audio_dts) + self.audio_edit.map_or(0, |edit| edit.skip_ns);
        // Only an explicit trim or a picture before the decode origin needs edits.
        let (first_pts, movie_scale) = match (self.audio_edit, &self.audio_cfg, video_start) {
            (Some(_), Some(cfg), pts) => (
                pts.map_or(audio_start, |p| p.min(audio_start)),
                cfg.timescale,
            ),
            (_, _, Some(pts)) if pts < i128::from(base) => {
                (pts, NonZeroU32::new(VIDEO_TIMESCALE).expect("non-zero"))
            }
            _ => return Ok(Default::default()),
        };
        let mut edits = InitEdits {
            movie_scale,
            ..Default::default()
        };
        let mut offsets = DecodeOffsets::default();
        if let Some(cfg) = &self.audio_cfg {
            let delay = presentation_delay(audio_start, first_pts, movie_scale)?;
            offsets.audio = rescale_signed_ns_to_ticks(
                i128::from(base) - i128::from(audio_dts),
                cfg.timescale.get(),
            );
            edits.audio = match self.audio_edit {
                Some(edit) => Some(edit_box(
                    delay,
                    edit.duration.map_or(0, |d| d.get()),
                    edit.media_time,
                )),
                None if delay != 0 => Some(edit_box(delay, 0, 0)),
                None => None,
            };
        }
        if self.video_cfg.is_some() {
            (edits.video, offsets.video) =
                self.video_init_timing(base, video_start, first_pts, movie_scale)?;
        }
        Ok((edits, offsets))
    }

    fn video_init_timing(
        &self,
        base: u64,
        video_start: Option<i128>,
        first_pts: i128,
        movie_scale: NonZeroU32,
    ) -> Mp4AdapterResult<(Option<EditBox>, i64)> {
        let (Some(video), Some(pts), Some(config)) =
            (self.video.samples.first(), video_start, &self.video_cfg)
        else {
            // A hard audio cut can publish the init before any video arrives.
            // Video will use the common decode clock, including the audio trim.
            let trim = rescale_signed_ns_to_ticks(first_pts - i128::from(base), VIDEO_TIMESCALE);
            return Ok(((trim > 0).then(|| edit_box(0, 0, trim)), 0));
        };
        let delay = presentation_delay(pts, first_pts, movie_scale)?;
        let dts = i128::from(video.dts_ns);
        // Preserve negative CTS as decode lead in tfdt. Use the same
        // quantized separation as the trun, even with an earlier audio DTS.
        let common_dts = rescale_signed_ns_to_ticks(dts - i128::from(base), VIDEO_TIMESCALE);
        let cts = VideoComposition::new(config.codec, base).offset(video.dts_ns, pts);
        let local_dts = (-cts).max(0);
        let media_time = cts.max(0);
        let edit = (delay != 0 || media_time != 0).then(|| edit_box(delay, 0, media_time));
        Ok((edit, local_dts - common_dts))
    }

    pub(crate) fn prepare_init(
        &self,
        raised_peak: Option<&MuxAudioConfig>,
    ) -> Mp4AdapterResult<PreparedInit> {
        if self.waiting_for_av2() {
            return Err(Mp4AdapterError::InvalidFragment(
                "cannot initialize AV2 before a closed sample establishes display dimensions"
                    .into(),
            ));
        }
        let av2 = self
            .video_cfg
            .as_ref()
            .is_some_and(|v| v.codec == VideoCodecCommon::AV2);
        let brands: &[FourCC] = match self.kind {
            InitKind::Fmp4(_) if av2 => &[FourCC::ISO5, FourCC::ISO6, FourCC::MP41, FourCC::AV02],
            // No segment index is written, so neither initialization
            // claims the indexed DASH file brand.
            InitKind::Fmp4(_) | InitKind::Segmented(super::SegmentProfile::IsoffLive, _) => {
                &[FourCC::ISO5, FourCC::ISO6, FourCC::MP41]
            }
            InitKind::Segmented(super::SegmentProfile::Cmaf, _) if av2 => &[
                FourCC::ISO5,
                FourCC::ISO6,
                FourCC::CMFC,
                FourCC::MP41,
                FourCC::AV02,
            ],
            InitKind::Segmented(super::SegmentProfile::Cmaf, _) => {
                &[FourCC::ISO5, FourCC::ISO6, FourCC::CMFC, FourCC::MP41]
            }
        };
        let (edits, mut offsets) = self.init_timing()?;
        offsets.video_edit =
            PresentationEdit::from_init(edits.video.as_ref(), edits.movie_scale, VIDEO_TIMESCALE)?;
        if let Some(cfg) = &self.audio_cfg {
            offsets.audio_edit = PresentationEdit::from_init(
                edits.audio.as_ref(),
                edits.movie_scale,
                cfg.timescale.get(),
            )?;
        }
        let (bytes, video_id, audio_id) = build_fragmented_init_segment(
            self.video_cfg.as_ref(),
            raised_peak.or(self.audio_cfg.as_ref()),
            brands,
            edits,
            self.cenc.as_ref(),
        )?;
        Ok(PreparedInit {
            bytes,
            video_id,
            audio_id,
            offsets,
        })
    }

    pub(crate) fn commit_init(&mut self, init: &PreparedInit) {
        self.video_id = init.video_id;
        self.audio_id = init.audio_id;
        self.offsets = init.offsets;
        self.stats.bytes_written += init.bytes.len() as u64;
    }

    pub(crate) fn flush_with_init(
        &mut self,
        init: Option<&PreparedInit>,
        boundary: Boundary<'_>,
    ) -> Mp4AdapterResult<Vec<Fragment>> {
        let Some(first_ns) = self.first_ns() else {
            return Ok(Vec::new());
        };
        let eff_video_id = init.map_or(self.video_id, |i| i.video_id);
        let eff_audio_id = init.map_or(self.audio_id, |i| i.audio_id);
        let offsets = init.map_or(self.offsets, |i| i.offsets);
        let base = self.base_ns.unwrap_or(first_ns);
        let prefix = boundary.startup_prefix.unwrap_or(usize::MAX);
        let video_samples = self.video.samples.len().min(prefix);
        let audio_samples = boundary
            .audio_before
            .map_or(self.audio.samples.len().min(prefix), |cut| {
                self.audio.samples.partition_point(|s| s.dts_ns < cut)
            });
        let next_audio = match self.audio.samples.get(audio_samples) {
            Some(next) => (!next.gap_before).then_some(next.dts_ns),
            None => boundary.next_audio,
        };

        // A track can have a hole while waiting for its peer's configuration
        // or next DTS. Each continuous run needs its own tfdt. Prepare every
        // moof before advancing either track or consuming any payload.
        // A late first audio packet can move the grid after the video
        // samples passed admission. Reconsider trun versions on that grid.
        let rebase = (self.av2.configured()
            && self.base_ns.is_none()
            && self.video.samples.first().is_some_and(|s| s.dts_ns > base))
        .then_some(VideoComposition::Av2 { origin_ns: base });
        let mut version = None;
        let mut videos = self.video.samples[..video_samples]
            .chunk_by(|prev, sample| {
                if sample.gap_before {
                    version = None;
                    return false;
                }
                let Some(clock) = rebase else {
                    return true;
                };
                let prior = version.or_else(|| clock.required_version(prev));
                let next = clock.required_version(sample);
                version = next.or(prior);
                prior.zip(next).is_none_or(|(a, b)| a == b)
            })
            .peekable();
        let mut audios = self.audio.samples[..audio_samples]
            .chunk_by(|_, s| !s.gap_before)
            .peekable();
        let mut video_cursor = self.video.next_dts_ticks;
        let mut audio_cursor = self.audio.next_dts_ticks;
        let mut video_iv = self.video_iv;
        let mut audio_iv = self.audio_iv;
        let mut fragments = Vec::new();
        let mut payload_bytes = 0;
        let mut stats = self.stats;
        loop {
            let video = videos.next().unwrap_or_default();
            let audio = audios.next().unwrap_or_default();
            if video.is_empty() && audio.is_empty() {
                break;
            }
            let mut payload = BytesMut::new();
            let mut prepared = Vec::with_capacity(2);
            let mut start_ns = u64::MAX;
            let mut end_ns = 0;
            let mut tracks = CmafTrackSpans::default();
            let mut video_start_ns = None;
            let mut audio_start_ns = None;
            if !video.is_empty() {
                let (video_codec, video_cenc_params) = match self.video_cfg.as_ref() {
                    Some(v) => (Some(v.codec), v.cenc_params.as_ref()),
                    None => (None, None),
                };
                let track = prepare_track_fragment(
                    TrackSpec {
                        track_id: eff_video_id.ok_or(Mp4AdapterError::NoSupportedTracks)?,
                        timescale: VIDEO_TIMESCALE,
                        decode_offset: offsets.video,
                        edit: offsets.video_edit,
                        default_step_ticks: self.video_cadence.step_ticks(VIDEO_TIMESCALE),
                        video_codec,
                        video_cenc_params,
                    },
                    base,
                    match videos.peek() {
                        Some(next) => (!next[0].gap_before).then_some(next[0].dts_ns),
                        None => boundary.next_video,
                    },
                    video,
                    video_cursor,
                    self.cenc.as_ref(),
                    video_iv.as_mut(),
                    &mut payload,
                )?;
                video_cursor = track.next_dts_ticks;
                start_ns = track.start_ns;
                end_ns = track.end_ns;
                video_start_ns = Some(track.start_ns);
                tracks.video = Some(track.span);
                prepared.push(track.prepared);
            }
            if !audio.is_empty() {
                let cfg = self
                    .audio_cfg
                    .as_ref()
                    .ok_or(Mp4AdapterError::NoSupportedTracks)?;
                let track = prepare_track_fragment(
                    TrackSpec {
                        track_id: eff_audio_id.ok_or(Mp4AdapterError::NoSupportedTracks)?,
                        timescale: cfg.timescale.get(),
                        decode_offset: offsets.audio,
                        edit: offsets.audio_edit,
                        default_step_ticks: cfg.default_sample_ticks,
                        video_codec: None,
                        video_cenc_params: None,
                    },
                    base,
                    next_audio.filter(|_| audios.peek().is_none()),
                    audio,
                    audio_cursor,
                    self.cenc.as_ref(),
                    audio_iv.as_mut(),
                    &mut payload,
                )?;
                audio_cursor = track.next_dts_ticks;
                start_ns = start_ns.min(track.start_ns);
                end_ns = end_ns.max(track.end_ns);
                audio_start_ns = Some(track.start_ns);
                tracks.audio = Some(track.span);
                prepared.push(track.prepared);
            }
            let sequence = u32::try_from(stats.fragments_written + 1).map_err(|_| {
                Mp4AdapterError::InvalidFragment("fragment sequence exhausted".into())
            })?;
            let bytes = encode_fmp4_fragment(sequence, prepared, &payload)?;
            payload_bytes += payload.len();
            stats.fragments_written += 1;
            stats.bytes_written += bytes.len() as u64;
            fragments.push(Fragment {
                bytes,
                last_ingested_at: video
                    .last()
                    .into_iter()
                    .chain(audio.last())
                    .map(|s| s.ingested_at)
                    .max(),
                video_samples: video.len(),
                audio_samples: audio.len(),
                tracks,
                start_ns,
                end_ns,
                video_start_ns,
                audio_start_ns,
            });
        }
        if !fragments.is_empty() {
            self.base_ns = Some(base);
            self.video.next_dts_ticks = video_cursor;
            self.audio.next_dts_ticks = audio_cursor;
            self.video_iv = video_iv;
            self.audio_iv = audio_iv;
            self.video.samples.drain(..video_samples);
            self.audio.samples.drain(..audio_samples);
            self.pending_bytes -= payload_bytes;
            stats.video_frames += video_samples as u64;
            stats.audio_frames += audio_samples as u64;
            self.stats = stats;
            if let Some(init) = init {
                self.commit_init(init);
            }
        }
        Ok(fragments)
    }
}

struct TrackSpec<'a> {
    track_id: u32,
    timescale: u32,
    decode_offset: i64,
    edit: PresentationEdit,
    default_step_ticks: u32,
    video_codec: Option<VideoCodecCommon>,
    video_cenc_params: Option<&'a CencVideoParams>,
}

#[allow(clippy::too_many_arguments)]
fn prepare_track_fragment(
    spec: TrackSpec<'_>,
    base_ns: u64,
    next_dts_ns: Option<u64>,
    samples: &[BufferedSample],
    mut cursor: u64,
    cenc: Option<&CencProtectionConfig>,
    iv_state: Option<&mut CencIvState>,
    mdat_payload: &mut BytesMut,
) -> Mp4AdapterResult<TrackFragment> {
    let TrackSpec {
        track_id,
        timescale,
        decode_offset,
        edit,
        default_step_ticks,
        video_codec,
        video_cenc_params,
    } = spec;
    // The audio track can move the common origin before initialization.
    // Recheck the final phase for every AV2 sample, including streams
    // with no content interpretation timing declaration.
    let decode = |ns: u64, cursor: u64| {
        let tick = rescale_ns_to_ticks(ns.saturating_sub(base_ns), timescale);
        if video_codec == Some(VideoCodecCommon::AV2) && (ns < base_ns || tick < cursor) {
            return Err(Mp4AdapterError::InvalidFragment(
                "AV2 sample timing would require shifting the declared DTS".into(),
            ));
        }
        Ok(tick.max(cursor))
    };
    let mut sample_points = Vec::with_capacity(samples.len());
    for sample in samples {
        let dts = decode(sample.dts_ns, cursor)?;
        // A cut on the other track may already have committed the input DTS.
        // Move presentation and decode times together, preserving signed CTS.
        let offset = match video_codec {
            Some(codec) => VideoComposition::new(codec, base_ns)
                .checked_offset(sample.dts_ns, sample.pts_ns)?,
            None => {
                rescale_signed_ns_to_ticks(sample.pts_ns - i128::from(sample.dts_ns), timescale)
            }
        };
        let pts = i64::try_from(dts)
            .ok()
            .and_then(|t| t.checked_add(offset))
            .ok_or_else(|| {
                Mp4AdapterError::InvalidFragment("presentation timestamp overflow".into())
            })?;
        let (minimum, intrinsic) = sample.duration_ticks(base_ns);
        cursor = dts
            .checked_add(u64::from(minimum))
            .ok_or_else(|| Mp4AdapterError::InvalidFragment("decode timestamp overflow".into()))?;
        sample_points.push((dts, pts, intrinsic));
    }

    let tfdt_base_ticks = sample_points[0].0;
    let next_dts_ticks = next_dts_ns.map(|ns| decode(ns, cursor)).transpose()?;
    let mut timings =
        compute_sample_timings(&sample_points, default_step_ticks.max(1), next_dts_ticks)?;
    let (first_pts, end_pts) = timings.presentation_bounds(None)?;
    let tfdt = tfdt_base_ticks
        .checked_add_signed(decode_offset)
        .ok_or_else(|| {
            Mp4AdapterError::InvalidFragment("fragment decode time outside the track clock".into())
        })?;
    let SampleTimings {
        durations,
        ctts: ctts_info,
        total_duration,
    } = timings;

    let end_ticks = tfdt_base_ticks
        .checked_add(total_duration)
        .ok_or_else(|| Mp4AdapterError::InvalidFragment("fragment duration overflow".into()))?;

    let mut payload_len = 0usize;
    let mut trun_samples = Vec::with_capacity(samples.len());
    let has_cts = ctts_info.is_some();
    let negative_cts = ctts_info.as_ref().is_some_and(|(neg, _)| *neg);
    let mut senc_entries = Vec::new();
    let mut raw_subsamples: Vec<Vec<SampleEncryptionSubsample>> = Vec::new();
    let mut use_subsamples = video_codec.is_some() && cenc.is_some();
    let mut iv_state = iv_state;

    for (idx, sample) in samples.iter().enumerate() {
        let len = u32::try_from(sample.payload.len()).map_err(|_| {
            Mp4AdapterError::InvalidFragment("fMP4 sample size exceeds u32::MAX".to_owned())
        })?;
        if let Some(cfg) = cenc {
            let stored_iv = match iv_state.as_deref_mut() {
                Some(state) => state.next_iv(cfg.per_sample_iv_size)?,
                None if cfg.per_sample_iv_size == 0 => Bytes::new(),
                None => {
                    return Err(Mp4AdapterError::CencError(
                        "missing CENC IV generator state".to_owned(),
                    ));
                }
            };
            let cipher_iv = if cfg.per_sample_iv_size == 0 {
                cfg.constant_iv.unwrap_or([0u8; 16]).to_vec()
            } else {
                stored_iv.to_vec()
            };
            let is_video = video_codec.is_some();
            let (crypt, skip) = cfg.pattern_for(is_video);
            let subs = match video_codec {
                Some(codec) => {
                    let params = video_cenc_params.ok_or_else(|| {
                        Mp4AdapterError::UnsupportedCodec(format!(
                            "CENC subsample parsing is not supported for {codec:?}"
                        ))
                    })?;
                    let built = build_video_subsamples(&sample.payload, codec, 4, params)?;
                    use_subsamples = true;
                    built
                }
                None => Vec::new(),
            };
            let mut buf = sample.payload.to_vec();
            encrypt_sample(
                cfg.scheme, &cfg.key, &cipher_iv, crypt, skip, &mut buf, &subs,
            )?;
            mdat_payload.extend_from_slice(&buf);
            senc_entries.push(SampleEncryptionEntry {
                iv: stored_iv,
                subsamples: Vec::new(),
            });
            raw_subsamples.push(subs);
        } else {
            mdat_payload.extend_from_slice(&sample.payload);
        }
        payload_len += sample.payload.len();

        let dur = durations[idx];

        let cts = ctts_info.as_ref().map(|(_, offs)| offs[idx]);
        trun_samples.push(TrunSample {
            duration: Some(dur),
            size: Some(len),
            flags: Some(if sample.is_sync {
                SampleFlags::keyframe()
            } else {
                SampleFlags::non_sync()
            }),
            composition_time_offset: has_cts.then(|| cts.unwrap_or(0)),
        });
    }

    let (saiz, saio, senc) = if cenc.is_some_and(|cfg| cfg.per_sample_iv_size > 0 || use_subsamples)
    {
        let mut sizes = Vec::with_capacity(senc_entries.len());
        for (i, entry) in senc_entries.iter_mut().enumerate() {
            let subs = std::mem::take(&mut raw_subsamples[i]);
            if use_subsamples && subs.is_empty() {
                return Err(Mp4AdapterError::CencError(
                    "video CENC sample produced empty subsample table".to_owned(),
                ));
            }
            let sz = entry.iv.len()
                + if use_subsamples {
                    2 + subs.len() * 6
                } else {
                    0
                };
            entry.subsamples = subs;
            sizes.push(u32::from(u8::try_from(sz).map_err(|_| {
                Mp4AdapterError::CencError("sample auxiliary info exceeds u8::MAX".to_owned())
            })?));
        }
        let default_sz = sizes
            .first()
            .copied()
            .filter(|&first| sizes.iter().all(|&s| s == first))
            .unwrap_or(0);
        let saiz_box = SampleAuxiliaryInformationSizesBox {
            full_header: FullBoxHeader::new(0, 0),
            aux_info_type: None,
            aux_info_type_parameter: None,
            default_sample_info_size: default_sz,
            sample_count: sizes.len() as u32,
            sample_info_sizes: if default_sz == 0 { sizes } else { Vec::new() },
        };
        let saio_box = SampleAuxiliaryInformationOffsetsBox {
            full_header: FullBoxHeader::new(0, 0),
            aux_info_type: None,
            aux_info_type_parameter: None,
            offsets: vec![0u64],
        };
        let senc_box = SampleEncryptionBox::from_entries(use_subsamples, &senc_entries)?;
        (vec![saiz_box], vec![saio_box], Some(senc_box))
    } else {
        (Vec::new(), Vec::new(), None)
    };

    let traf = TrackFragmentBox {
        tfhd: TrackFragmentHeaderBox {
            full_header: FullBoxHeader::new(0, TfhdFlags::DEFAULT_BASE_IS_MOOF),
            track_id,
            base_data_offset: None,
            sample_description_index: None,
            default_sample_duration: None,
            default_sample_size: None,
            default_sample_flags: None,
        },
        tfdt: Some(TrackFragmentDecodeTimeBox {
            full_header: FullBoxHeader::new(1, 0),
            base_media_decode_time: tfdt,
        }),
        truns: vec![TrackRunBox {
            full_header: FullBoxHeader::new(u8::from(negative_cts), 0),
            sample_count: trun_samples.len() as u32,
            data_offset: Some(0),
            first_sample_flags: None,
            samples: trun_samples,
        }],
        sdtp: None,
        sbgp: Vec::new(),
        sgpd: Vec::new(),
        saiz,
        saio,
        senc,
    };
    Ok(TrackFragment {
        prepared: PreparedTraf { traf, payload_len },
        span: CmafTrackSpan {
            timescale,
            start: edit.at(tfdt, first_pts)?,
            end: edit.at(tfdt, end_pts)?,
            payload_bytes: payload_len,
            starts_with_sync_sample: samples[0].is_sync,
        },
        next_dts_ticks: end_ticks,
        start_ns: rescale_ticks_to_ns(tfdt_base_ticks, timescale),
        end_ns: rescale_ticks_to_ns(end_ticks, timescale),
    })
}
