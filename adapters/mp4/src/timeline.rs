mod video;

pub use video::{VideoEdit, VideoSampleEdit};

use std::num::{NonZeroU32, NonZeroU64};

use codec_common::audio::{AudioCodecCommon, AudioPresentation};
use media_core::sample::SampleClock;
use mp4_formats::boxes::{CttsEntries, EditListBox, EditListEntry, TrackBox};

use crate::errors::{Mp4AdapterError, Mp4AdapterResult};

/// Expanded per-sample location and normalized timestamps in nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexedSample {
    pub file_offset: u64,
    pub size: u32,
    pub clock: SampleClock,
    pub dts_ns: i128,
    pub pts_ns: i128,
    pub duration_ns: u64,
    pub is_sync: bool,
    pub sample_description_index: u32,
}

#[inline]
pub fn ticks_to_ns(ticks: i128, timescale: NonZeroU32) -> i128 {
    (ticks * 1_000_000_000) / i128::from(timescale.get())
}

#[inline]
pub fn u_ticks_to_ns(ticks: u64, timescale: NonZeroU32) -> u64 {
    ((u128::from(ticks) * 1_000_000_000) / u128::from(timescale.get())) as u64
}

/// Expand all ISO BMFF sample tables (`stts`, `ctts`, `stsc`, `stsz`, `stco`/`co64`, `stss`, `elst`)
/// for a single `trak` into an ordered list of [`IndexedSample`] entries.
pub fn expand_track_samples(
    track: &TrackBox,
    movie_timescale: NonZeroU32,
    file_len: Option<u64>,
) -> Mp4AdapterResult<Vec<IndexedSample>> {
    expand_samples(track, movie_timescale, file_len, true)
}

/// Physical layout is still useful when an stsc run refers to a missing
/// description. Validate each extent against its mdat once located.
pub fn index_track_samples(
    track: &TrackBox,
    movie_timescale: NonZeroU32,
) -> Mp4AdapterResult<Vec<IndexedSample>> {
    expand_samples(track, movie_timescale, None, false)
}

fn expand_samples(
    track: &TrackBox,
    movie_timescale: NonZeroU32,
    file_len: Option<u64>,
    validate_descriptions: bool,
) -> Mp4AdapterResult<Vec<IndexedSample>> {
    let track_id = track.tkhd.track_id;
    let stbl = &track.mdia.minf.stbl;
    let sample_count = stbl.stsz.sample_count() as usize;
    if sample_count == 0 {
        return Ok(Vec::new());
    }
    if stbl.stsc.entries.is_empty() || stbl.stco.offsets.is_empty() {
        return Err(Mp4AdapterError::InvalidSampleTable(format!(
            "track {track_id} has {sample_count} samples but empty stsc or stco"
        )));
    }

    // 1. Expand stsc + stco + stsz into (file_offset, size, sample_description_index).
    let stsd_count = u32::try_from(stbl.stsd.entries.len()).unwrap_or(u32::MAX);
    let chunk_offsets = &stbl.stco.offsets;
    let stsc = &stbl.stsc.entries;
    if stsc[0].first_chunk.get() != 1 {
        return Err(Mp4AdapterError::InvalidSampleTable(format!(
            "track {track_id} stsc must start at chunk 1, got {}",
            stsc[0].first_chunk
        )));
    }
    for entry in stsc {
        if validate_descriptions && entry.sample_description_index.get() > stsd_count {
            return Err(Mp4AdapterError::InvalidSampleTable(format!(
                "track {track_id} stsc sample_description_index {} exceeds stsd entry count {stsd_count}",
                entry.sample_description_index
            )));
        }
    }
    for win in stsc.windows(2) {
        if win[1].first_chunk <= win[0].first_chunk {
            return Err(Mp4AdapterError::InvalidSampleTable(format!(
                "track {track_id} non-monotonic stsc first_chunk {} -> {}",
                win[0].first_chunk, win[1].first_chunk
            )));
        }
    }

    // Uniform stsz can describe billions of samples using only eight bytes.
    // Check the expanded allocation and timing coverage before reserving it.
    if sample_count > (512 * 1024 * 1024) / size_of::<IndexedSample>() {
        return Err(Mp4AdapterError::InvalidSampleTable(format!(
            "track {track_id} sample index exceeds 512 MiB"
        )));
    }
    let verify_count = |table: &str, count: u64| {
        if count == sample_count as u64 {
            Ok(())
        } else {
            Err(Mp4AdapterError::InvalidSampleTable(format!(
                "track {track_id} {table} covers {count} samples, expected {sample_count}"
            )))
        }
    };
    verify_count(
        "stts",
        stbl.stts
            .entries
            .iter()
            .map(|e| u64::from(e.sample_count))
            .sum(),
    )?;
    if let Some(ctts) = &stbl.ctts {
        verify_count(
            "ctts",
            match &ctts.entries {
                CttsEntries::V0(entries) => entries.iter().map(|e| u64::from(e.sample_count)).sum(),
                CttsEntries::V1(entries) => entries.iter().map(|e| u64::from(e.sample_count)).sum(),
            },
        )?;
    }
    let mut samples = Vec::with_capacity(sample_count);
    let mut sample_idx = 0usize;
    let mut stsc_idx = 0usize;

    for (chunk_idx_0, &chunk_offset) in chunk_offsets.iter().enumerate() {
        if sample_idx >= sample_count {
            break;
        }
        let chunk_num_1 = (chunk_idx_0 + 1) as u32;
        while stsc_idx + 1 < stsc.len() && chunk_num_1 >= stsc[stsc_idx + 1].first_chunk.get() {
            stsc_idx += 1;
        }
        let run = &stsc[stsc_idx];
        let mut cursor_offset = chunk_offset;
        let mut remaining_in_chunk = run.samples_per_chunk;
        while remaining_in_chunk > 0 && sample_idx < sample_count {
            let size = stbl.stsz.size_at(sample_idx).ok_or_else(|| {
                Mp4AdapterError::InvalidSampleTable(format!(
                    "track {track_id} missing sample size at {sample_idx}"
                ))
            })?;
            let end_offset = cursor_offset.checked_add(u64::from(size)).ok_or_else(|| {
                Mp4AdapterError::InvalidSampleTable(format!(
                    "track {track_id} sample offset overflow at {sample_idx}"
                ))
            })?;
            if let Some(limit) = file_len
                && end_offset > limit
            {
                return Err(Mp4AdapterError::SampleOutOfBounds {
                    track_id,
                    sample_index: sample_idx,
                    offset: cursor_offset,
                    size,
                    file_len: limit,
                });
            }
            samples.push(IndexedSample {
                file_offset: cursor_offset,
                size,
                clock: SampleClock {
                    timescale: track.mdia.mdhd.timescale,
                    dts: 0,
                    composition_offset: 0,
                    duration: 0,
                },
                dts_ns: 0,
                pts_ns: 0,
                duration_ns: 0,
                is_sync: false,
                sample_description_index: run.sample_description_index.get(),
            });
            cursor_offset = end_offset;
            remaining_in_chunk -= 1;
            sample_idx += 1;
        }
    }

    if samples.len() != sample_count {
        return Err(Mp4AdapterError::InvalidSampleTable(format!(
            "track {track_id} chunk map covered {} samples, expected {sample_count}",
            samples.len()
        )));
    }

    // 2. Compute raw DTS + sample duration from stts.
    let timescale = track.mdia.mdhd.timescale;
    let mut dts_ticks: u64 = 0;
    let mut idx = 0usize;
    for entry in &stbl.stts.entries {
        for _ in 0..entry.sample_count {
            samples[idx].clock.dts = dts_ticks;
            samples[idx].clock.duration = entry.sample_delta;
            let dts_ns = ticks_to_ns(i128::from(dts_ticks), timescale);
            let dur_ns = u_ticks_to_ns(u64::from(entry.sample_delta), timescale);
            samples[idx].dts_ns = dts_ns;
            samples[idx].pts_ns = dts_ns;
            samples[idx].duration_ns = dur_ns;
            dts_ticks += u64::from(entry.sample_delta);
            idx += 1;
        }
    }

    // Add the signed offset in track ticks and round once, just like trun.
    if let Some(ctts) = &stbl.ctts {
        let mut it = samples.iter_mut();
        let mut run = |count: u32, offset: i64| {
            for sample in it.by_ref().take(count as usize) {
                sample.clock.composition_offset = offset;
                sample.pts_ns = ticks_to_ns(sample.clock.pts(), timescale);
            }
        };
        match &ctts.entries {
            CttsEntries::V0(entries) => {
                for entry in entries {
                    run(entry.sample_count, i64::from(entry.sample_offset));
                }
            }
            CttsEntries::V1(entries) => {
                for entry in entries {
                    run(entry.sample_count, i64::from(entry.sample_offset));
                }
            }
        }
    }

    // 4. Sync sample flags (absence of stss => every sample is a sync sample per ISO 14496-12 §8.6.2).
    if let Some(stss) = &stbl.stss {
        for &num_1 in &stss.sample_numbers {
            let idx_0 = (num_1.get() - 1) as usize;
            if let Some(sample) = samples.get_mut(idx_0) {
                sample.is_sync = true;
            }
        }
    } else {
        for sample in &mut samples {
            sample.is_sync = true;
        }
    }

    // 5. Apply EditListBox (`elst`) start offset / empty delay on signed timeline.
    let edit_shift_ns = compute_edit_shift_ns(track, movie_timescale);
    if edit_shift_ns != 0 {
        for sample in &mut samples {
            sample.dts_ns += edit_shift_ns;
            sample.pts_ns += edit_shift_ns;
        }
    }

    Ok(samples)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct MediaEditError(&'static str);

impl MediaEditError {
    pub fn reason(self) -> &'static str {
        self.0
    }
}

/// The single normal-speed interval common to the decoder origin, PCM
/// trimming and movie presentation. Preserve the two original tick units.
struct MediaInterval {
    delay: u64,
    start: u64,
    duration: u64,
}

impl MediaInterval {
    fn parse(list: &EditListBox) -> Result<Self, MediaEditError> {
        match list.full_header.flags {
            0 => {}
            1 => return Err(MediaEditError("repeated edit lists are not supported")),
            _ => return Err(MediaEditError("reserved flags in the edit list")),
        }
        let Some((active, leading)) = list.entries.split_last() else {
            return Err(MediaEditError("edit list has no media interval"));
        };
        if !leading.iter().all(EditListEntry::is_empty) {
            return Err(MediaEditError("multiple media edits are not supported"));
        }
        let start = u64::try_from(active.media_time)
            .map_err(|_| MediaEditError("negative media_time in the last edit is not supported"))?;
        if list
            .entries
            .iter()
            .any(|e| e.media_rate_integer != 1 || e.media_rate_fraction != 0)
        {
            return Err(MediaEditError(
                "dwell and non-unit edit rates are not supported",
            ));
        }
        let delay = leading
            .iter()
            .try_fold(0u64, |total, e| total.checked_add(e.segment_duration))
            .ok_or(MediaEditError("edit delay exceeds the movie clock"))?;
        let duration = active.segment_duration;
        delay
            .checked_add(duration)
            .ok_or(MediaEditError("edit end exceeds the movie clock"))?;
        Ok(Self {
            delay,
            start,
            duration,
        })
    }

    fn from_track(track: &TrackBox) -> Option<Self> {
        Self::parse(track.edts.as_ref()?.elst.as_ref()?).ok()
    }
}

/// Signed decoder offset for a representable edit. Unsupported edit lists
/// must not shift other tracks during normalization. Use `VideoEdit` for
/// presentation eligibility and an explicit reason for rejection.
pub fn compute_edit_shift_ns(track: &TrackBox, movie_timescale: NonZeroU32) -> i128 {
    let Some(edit) = MediaInterval::from_track(track) else {
        return 0;
    };
    ticks_to_ns(edit.delay.into(), movie_timescale)
        - ticks_to_ns(edit.start.into(), track.mdia.mdhd.timescale)
}

/// A representable track edit in its original movie and media clocks.
/// Keep these ticks until the output sample rate is known.
#[derive(Clone, Copy, Debug)]
pub struct PresentationEdit {
    pub(crate) end_ns: Option<i128>,
    media_timescale: NonZeroU32,
    movie_timescale: NonZeroU32,
    skip_ticks: u64,
    duration: Option<NonZeroU64>,
    decoded_ticks: u64,
}

impl PresentationEdit {
    /// Only a single unit-rate interval after any leading delay is
    /// representable by a trim. A series of cuts needs a different playback plan.
    pub(crate) fn from_track(
        track: &TrackBox,
        movie_timescale: NonZeroU32,
        decoded_ticks: u64,
    ) -> Option<Self> {
        let edit = MediaInterval::from_track(track)?;
        if edit.duration == 0 && edit.start == 0 {
            return None;
        }
        // A fragmented initialization may specify priming before the final
        // length is known. Do not infer a presentation end from that edit.
        let duration = NonZeroU64::new(edit.duration);
        let end_ns =
            duration.map(|length| ticks_to_ns((edit.delay + length.get()).into(), movie_timescale));
        Some(Self {
            end_ns,
            media_timescale: track.mdia.mdhd.timescale,
            movie_timescale,
            skip_ticks: edit.start,
            duration,
            decoded_ticks,
        })
    }

    /// Opus carries priming in dOps. Applying the same trim again from
    /// the edit list would discard decoded samples twice.
    pub fn for_audio(self, codec: AudioCodecCommon) -> Option<Self> {
        (codec != AudioCodecCommon::OPUS).then_some(self)
    }

    fn samples(ticks: u64, timescale: NonZeroU32, sample_rate: u32) -> u128 {
        let scale = u128::from(timescale.get());
        (u128::from(ticks) * u128::from(sample_rate) + scale / 2) / scale
    }

    /// Absolute half-open PCM interval. A decoder may discover a different
    /// rate from the one in stsd. The original ticks avoid double rounding.
    pub fn audio_interval(self, sample_rate: u32) -> std::ops::Range<u128> {
        let start = Self::samples(self.skip_ticks, self.media_timescale, sample_rate);
        let end = self.duration.map_or(u128::MAX, |length| {
            start + Self::samples(length.get(), self.movie_timescale, sample_rate)
        });
        start..end
    }

    /// The first tfhd can override the default sample description. Convert
    /// only after resolving the packet's actual decoder and PCM sample rate.
    pub fn audio(self, sample_rate: u32) -> Mp4AdapterResult<Option<AudioPresentation>> {
        let checked = |samples: u128| {
            u64::try_from(samples).map_err(|_| {
                Mp4AdapterError::InvalidSampleTable("audio edit exceeds the sample clock".into())
            })
        };
        let interval = self.audio_interval(sample_rate);
        let skip_samples = checked(interval.start)?;
        let play_samples = if self.duration.is_some() {
            let Some(play) = NonZeroU64::new(checked(interval.end - interval.start)?) else {
                return Ok(None);
            };
            if skip_samples == 0
                && self.decoded_ticks != 0
                && play.get()
                    >= checked(Self::samples(
                        self.decoded_ticks,
                        self.media_timescale,
                        sample_rate,
                    ))?
            {
                return Ok(None);
            }
            Some(play)
        } else {
            None
        };
        if skip_samples == 0 && play_samples.is_none() {
            return Ok(None);
        }
        Ok(Some(AudioPresentation {
            skip_samples,
            play_samples,
        }))
    }
}

/// Shift all selected track timelines together by `-min_ts` whenever any DTS, PTS, or
/// caller-supplied preroll floor is negative, guaranteeing `>= 0` unsigned `MediaFrame`
/// timestamps while preserving exact inter-track sync.
pub(crate) fn normalize_timelines_with_floor(
    tracks: &mut [&mut Vec<IndexedSample>],
    floor_ns: i128,
) -> i128 {
    let mut min_ts: i128 = floor_ns.min(0);
    for track in tracks.iter() {
        for sample in track.iter() {
            min_ts = min_ts.min(sample.dts_ns).min(sample.pts_ns);
        }
    }
    if min_ts < 0 {
        let shift = -min_ts;
        for track in tracks.iter_mut() {
            for sample in track.iter_mut() {
                sample.dts_ns += shift;
                sample.pts_ns += shift;
            }
        }
        shift
    } else {
        0
    }
}

/// Shift all selected track timelines together by `-min_ts` whenever any DTS or PTS is negative,
/// guaranteeing `>= 0` unsigned `MediaFrame` timestamps while preserving exact inter-track sync.
pub fn normalize_timelines(tracks: &mut [&mut Vec<IndexedSample>]) -> i128 {
    normalize_timelines_with_floor(tracks, 0)
}
