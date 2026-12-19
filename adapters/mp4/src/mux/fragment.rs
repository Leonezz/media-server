//! Prepare both tracks against a single origin. The buffers and their cursors
//! advance only after all boxes, including the final data offsets, encode.
use std::num::NonZeroU32;

use bytes::{Bytes, BytesMut};
use mp4_formats::{
    boxes::{
        SampleFlags, TfhdFlags, TrackFragmentBox, TrackFragmentDecodeTimeBox,
        TrackFragmentHeaderBox, TrackRunBox, TrunSample,
    },
    fourcc::FourCC,
    header::FullBoxHeader,
};

use super::{
    BufferedSample, Mp4MuxStats, MuxAudioConfig, MuxVideoConfig, PendingSample, Track,
    TrackSelection, VIDEO_TIMESCALE,
    boxes::{InitEdits, PreparedTraf, build_fragmented_init_segment, encode_fmp4_fragment},
    timing::{
        AudioEdit, Cadence, SampleTimings, compute_sample_timings, edit_box, presentation_delay,
        rescale_ns_to_ticks, rescale_signed_ns_to_ticks, rescale_ticks_to_ns,
    },
};
use crate::errors::{Mp4AdapterError, Mp4AdapterResult};

pub(crate) enum InitKind {
    Fmp4,
    Cmaf,
}

pub(crate) struct PreparedInit {
    pub(crate) bytes: Bytes,
    video_id: Option<u32>,
    audio_id: Option<u32>,
    offsets: DecodeOffsets,
}

/// Only the serialized tfdt is local to each edited track. All cursors,
/// cut decisions and reported intervals stay on the common decode clock.
#[derive(Clone, Copy, Default)]
struct DecodeOffsets {
    video: i64,
    audio: i64,
}

#[derive(Default)]
pub(crate) struct TrackBuffer {
    pub(super) clock: Option<super::tracks::TrackClock>,
    pub(super) next_dts_ticks: u64,
    pub(crate) samples: Vec<BufferedSample>,
}

pub(crate) struct FragmentMux {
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
    pub(crate) stats: Mp4MuxStats,
}

#[derive(Default)]
pub(crate) struct Boundary {
    next_video: Option<u64>,
    next_audio: Option<u64>,
    audio_before: Option<u64>,
    startup_prefix: Option<usize>,
}

impl Boundary {
    pub(crate) fn before(pending: &PendingSample) -> Self {
        let next = (!pending.sample.gap_before).then_some(pending.sample.dts_ns);
        match pending.track {
            Track::Video { .. } => Self {
                next_video: next,
                ..Self::default()
            },
            Track::Audio { .. } => Self {
                next_audio: next,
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

struct TrackFragment {
    prepared: PreparedTraf,
    next_dts_ticks: u64,
    start_ns: u64,
    end_ns: u64,
}

impl FragmentMux {
    pub(crate) fn new(selection: TrackSelection, payload_limit: usize) -> Self {
        Self {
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
            stats: Mp4MuxStats::default(),
        }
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
    pub(crate) fn video_cut(&self, next: &PendingSample) -> Boundary {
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

    pub(crate) fn incompatible_trun_version(&self, next: &PendingSample) -> bool {
        if !matches!(next.track, Track::Video { .. }) || self.video.samples.is_empty() {
            return false;
        }
        let next_cts = next.sample.video_cts_ticks();
        if next_cts < 0 {
            self.video
                .samples
                .iter()
                .any(|s| s.video_cts_ticks() > i64::from(i32::MAX))
        } else if next_cts > i64::from(i32::MAX) {
            self.video.samples.iter().any(|s| s.video_cts_ticks() < 0)
        } else {
            false
        }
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
        if matches!(self.selection, TrackSelection::Configured)
            && !self.initialized()
            && self.audio_cfg.is_some()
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
        let audio_info = self
            .audio_edit
            .zip(self.audio_cfg.as_ref())
            .zip(self.audio.samples.first());
        let video_start = self.video.samples.iter().map(|s| s.pts_ns).min();
        if audio_info.is_none() && !video_start.is_some_and(|pts| pts < i128::from(base)) {
            return Ok(Default::default());
        }
        let movie_scale = audio_info.map_or(
            NonZeroU32::new(VIDEO_TIMESCALE).expect("non-zero"),
            |((_, cfg), _)| cfg.timescale,
        );
        let audio_start = if let Some(((edit, _), audio)) = audio_info {
            Some(i128::from(audio.dts_ns) + edit.skip_ns)
        } else if let Some(audio) = self.audio.samples.first() {
            Some(i128::from(audio.dts_ns))
        } else if self.audio_cfg.is_some() {
            Some(i128::from(base))
        } else {
            None
        };
        let first_pts = match (audio_start, video_start) {
            (Some(a), Some(v)) => a.min(v),
            (Some(a), None) => a,
            (None, Some(v)) => v,
            (None, None) => i128::from(base),
        };
        let mut offsets = DecodeOffsets::default();
        let mut edits = InitEdits {
            movie_scale,
            audio: None,
            video: None,
        };
        if let Some(((edit, cfg), audio)) = audio_info {
            let delay = presentation_delay(
                i128::from(audio.dts_ns) + edit.skip_ns,
                first_pts,
                movie_scale,
            )?;
            offsets.audio = rescale_signed_ns_to_ticks(
                i128::from(base) - i128::from(audio.dts_ns),
                cfg.timescale.get(),
            );
            edits.audio = Some(edit_box(
                delay,
                edit.duration.map_or(0, |d| d.get()),
                edit.media_time,
            ));
        } else if let Some(cfg) = &self.audio_cfg {
            let audio_dts = self.audio.samples.first().map_or(base, |a| a.dts_ns);
            let delay = presentation_delay(i128::from(audio_dts), first_pts, movie_scale)?;
            if !self.audio.samples.is_empty() {
                offsets.audio = rescale_signed_ns_to_ticks(
                    i128::from(base) - i128::from(audio_dts),
                    cfg.timescale.get(),
                );
            }
            if delay != 0 {
                edits.audio = Some(edit_box(delay, 0, 0));
            }
        }
        if let (Some(video), Some(pts)) = (self.video.samples.first(), video_start) {
            let delay = presentation_delay(pts, first_pts, movie_scale)?;
            let origin = i128::from(video.dts_ns).min(pts);
            // A negative CTS may put the earliest picture before both
            // decode clocks. Keep the lead in tfdt so its PTS stays at zero.
            let common_dts =
                rescale_signed_ns_to_ticks(i128::from(video.dts_ns - base), VIDEO_TIMESCALE);
            let local_dts =
                rescale_signed_ns_to_ticks(i128::from(video.dts_ns) - origin, VIDEO_TIMESCALE);
            offsets.video = local_dts - common_dts;
            let media_time = rescale_signed_ns_to_ticks(pts - origin, VIDEO_TIMESCALE);
            if delay != 0 || media_time != 0 {
                // Video has no declared end at init. Do not cut it at the audio tail.
                edits.video = Some(edit_box(delay, 0, media_time));
            }
        } else if self.video_cfg.is_some() {
            let media_time =
                rescale_signed_ns_to_ticks(first_pts - i128::from(base), VIDEO_TIMESCALE);
            if media_time > 0 {
                edits.video = Some(edit_box(0, 0, media_time));
            }
        }
        Ok((edits, offsets))
    }

    pub(crate) fn prepare_init(&self, kind: InitKind) -> Mp4AdapterResult<PreparedInit> {
        let brands: &[FourCC] = match kind {
            InitKind::Fmp4 => &[FourCC::ISO5, FourCC::ISO6, FourCC::MP41],
            InitKind::Cmaf => &[FourCC::ISO5, FourCC::ISO6, FourCC::CMFC, FourCC::MP41],
        };
        let (edits, offsets) = self.init_timing()?;
        let (bytes, video_id, audio_id) = build_fragmented_init_segment(
            self.video_cfg.as_ref(),
            self.audio_cfg.as_ref(),
            brands,
            edits,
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
        boundary: Boundary,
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
        let mut videos = self.video.samples[..video_samples]
            .chunk_by(|_, s| !s.gap_before)
            .peekable();
        let mut audios = self.audio.samples[..audio_samples]
            .chunk_by(|_, s| !s.gap_before)
            .peekable();
        let mut video_cursor = self.video.next_dts_ticks;
        let mut audio_cursor = self.audio.next_dts_ticks;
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
            let mut video_start_ns = None;
            let mut audio_start_ns = None;
            if !video.is_empty() {
                let track = prepare_track_fragment(
                    TrackSpec {
                        track_id: eff_video_id.ok_or(Mp4AdapterError::NoSupportedTracks)?,
                        timescale: VIDEO_TIMESCALE,
                        decode_offset: offsets.video,
                        default_step_ticks: self.video_cadence.step_ticks(VIDEO_TIMESCALE),
                    },
                    base,
                    boundary.next_video.filter(|_| videos.peek().is_none()),
                    video,
                    video_cursor,
                    &mut payload,
                )?;
                video_cursor = track.next_dts_ticks;
                start_ns = track.start_ns;
                end_ns = track.end_ns;
                video_start_ns = Some(track.start_ns);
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
                        default_step_ticks: cfg.default_sample_ticks,
                    },
                    base,
                    next_audio.filter(|_| audios.peek().is_none()),
                    audio,
                    audio_cursor,
                    &mut payload,
                )?;
                audio_cursor = track.next_dts_ticks;
                start_ns = start_ns.min(track.start_ns);
                end_ns = end_ns.max(track.end_ns);
                audio_start_ns = Some(track.start_ns);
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

struct TrackSpec {
    track_id: u32,
    timescale: u32,
    decode_offset: i64,
    default_step_ticks: u32,
}

fn prepare_track_fragment(
    spec: TrackSpec,
    base_ns: u64,
    next_dts_ns: Option<u64>,
    samples: &[BufferedSample],
    mut cursor: u64,
    mdat_payload: &mut BytesMut,
) -> Mp4AdapterResult<TrackFragment> {
    let TrackSpec {
        track_id,
        timescale,
        decode_offset,
        default_step_ticks,
    } = spec;
    let mut sample_points = Vec::with_capacity(samples.len());
    for sample in samples {
        let dts = rescale_ns_to_ticks(sample.dts_ns.saturating_sub(base_ns), timescale).max(cursor);
        // A cut on the other track may already have committed the input DTS.
        // Move presentation and decode times together, preserving signed CTS.
        let offset =
            rescale_signed_ns_to_ticks(sample.pts_ns - i128::from(sample.dts_ns), timescale);
        let pts = i64::try_from(dts)
            .ok()
            .and_then(|t| t.checked_add(offset))
            .ok_or_else(|| {
                Mp4AdapterError::InvalidFragment("presentation timestamp overflow".into())
            })?;
        cursor = dts
            .checked_add(u64::from(sample.intrinsic_duration_ticks.unwrap_or(1)))
            .ok_or_else(|| Mp4AdapterError::InvalidFragment("decode timestamp overflow".into()))?;
        sample_points.push((dts, pts, sample.intrinsic_duration_ticks));
    }

    let tfdt_base_ticks = sample_points[0].0;
    let next_dts_ticks = next_dts_ns
        .map(|ns| rescale_ns_to_ticks(ns.saturating_sub(base_ns), timescale).max(cursor));
    let SampleTimings {
        durations,
        ctts: ctts_info,
        total_duration,
    } = compute_sample_timings(&sample_points, default_step_ticks.max(1), next_dts_ticks)?;

    let end_ticks = tfdt_base_ticks
        .checked_add(total_duration)
        .ok_or_else(|| Mp4AdapterError::InvalidFragment("fragment duration overflow".into()))?;

    let mut payload_len = 0usize;
    let mut trun_samples = Vec::with_capacity(samples.len());
    let has_cts = ctts_info.is_some();
    let negative_cts = ctts_info.as_ref().is_some_and(|(neg, _)| *neg);

    for (idx, sample) in samples.iter().enumerate() {
        let len = u32::try_from(sample.payload.len()).map_err(|_| {
            Mp4AdapterError::InvalidFragment("fMP4 sample size exceeds u32::MAX".to_owned())
        })?;
        mdat_payload.extend_from_slice(&sample.payload);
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
            base_media_decode_time: tfdt_base_ticks
                .checked_add_signed(decode_offset)
                .ok_or_else(|| {
                    Mp4AdapterError::InvalidFragment(
                        "fragment decode time outside the track clock".into(),
                    )
                })?,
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
        saiz: Vec::new(),
        saio: Vec::new(),
        senc: None,
    };
    Ok(TrackFragment {
        prepared: PreparedTraf { traf, payload_len },
        next_dts_ticks: end_ticks,
        start_ns: rescale_ticks_to_ns(tfdt_base_ticks, timescale),
        end_ns: rescale_ticks_to_ns(end_ticks, timescale),
    })
}
