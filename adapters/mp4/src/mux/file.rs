use std::{
    collections::VecDeque,
    io::{Seek, SeekFrom, Write},
    num::{NonZeroU32, NonZeroU64},
};

use super::{
    DEFAULT_MAX_FRAGMENT_BYTES, MOVIE_TIMESCALE, Mp4MuxStats, MuxAudioConfig, MuxVideoConfig,
    VIDEO_TIMESCALE,
    av2::{
        Av2FileRemuxEntry, Av2FileValidator, Av2PairSample, Av2PairValidator, Av2RemuxEntry,
        Av2Track, Prepared,
    },
    build_mux_audio_config, encode_video_sample_payload, require_codec,
    timing::{
        AudioEdit, Cadence, SampleTimings, compute_sample_timings, edit_box, gcd,
        presentation_delay, rescale_ns_to_ticks, rescale_signed_ticks_to_ns,
        video_composition_tick,
    },
};
use crate::{
    errors::{Mp4AdapterError, Mp4AdapterResult},
    track::{Av2PairLayout, encode_video_sample_entry, supports_audio_codec},
};
use bytes::Bytes;
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{AudioCodecCommon, AudioFrameInfo, AudioPresentation},
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};
use media_core::{MediaFrame, sample::SampleClock};
use mp4_formats::{
    boxes::{
        Av2SampleEntryKind, ChunkOffsetBox, CompositionOffsetBox, CttsEntries, CttsEntryV0,
        CttsEntryV1, EditBox, FileTypeBox, HandlerBox, HandlerType, MediaBox, MediaHeaderBox,
        MediaInformationBox, MovieBox, MovieHeaderBox, SampleDescriptionBox, SampleEntry,
        SampleSizeBox, SampleSizeMode, SampleTableBox, SampleToChunkBox, StscEntry, SttsEntry,
        SyncSampleBox, TimeToSampleBox, TrackBox, TrackHeaderBox, TrackReferenceBox,
        TrackReferenceTypeBox,
    },
    fourcc::FourCC,
    header::{FullBoxHeader, encode_box},
};

#[derive(Debug, Clone)]
struct StdSampleRecord {
    visual: super::visual::VisualIndices,
    file_offset: u64,
    size: u32,
    dts_ticks: u64,
    pts_ticks: i64,
    is_sync: bool,
    intrinsic_duration_ticks: Option<u32>,
    sample_description_index: NonZeroU32,
}

fn sync_sample_box(records: &[StdSampleRecord]) -> Mp4AdapterResult<Option<SyncSampleBox>> {
    if records.iter().all(|s| s.is_sync) {
        return Ok(None);
    }
    let sample_numbers = records
        .iter()
        .enumerate()
        .filter(|(_, sample)| sample.is_sync)
        .map(|(idx, _)| {
            u32::try_from(idx + 1)
                .ok()
                .and_then(NonZeroU32::new)
                .ok_or_else(|| {
                    Mp4AdapterError::InvalidSampleTable("sync sample number exceeds u32".into())
                })
        })
        .collect::<Mp4AdapterResult<_>>()?;
    Ok(Some(SyncSampleBox {
        full_header: FullBoxHeader::new(0, 0),
        sample_numbers,
    }))
}

fn rle_stsc(records: &[StdSampleRecord]) -> SampleToChunkBox {
    let mut entries: Vec<StscEntry> = Vec::new();
    for (idx, rec) in records.iter().enumerate() {
        if entries
            .last()
            .is_some_and(|last| last.sample_description_index == rec.sample_description_index)
        {
            continue;
        }
        entries.push(StscEntry {
            first_chunk: NonZeroU32::new((idx + 1) as u32).expect("non-zero"),
            samples_per_chunk: 1,
            sample_description_index: rec.sample_description_index,
        });
    }
    SampleToChunkBox {
        full_header: FullBoxHeader::new(0, 0),
        entries,
    }
}

/// stts and ctts count consecutive equal values in decode order.
fn timing_runs<T: Copy + Eq>(values: &[T]) -> impl Iterator<Item = Mp4AdapterResult<(u32, T)>> {
    values.chunk_by(|a, b| a == b).map(|run| {
        let count = u32::try_from(run.len())
            .map_err(|_| Mp4AdapterError::InvalidSampleTable("timing run exceeds u32".into()))?;
        Ok((count, run[0]))
    })
}

fn rle_stts(durations: &[u32]) -> Mp4AdapterResult<TimeToSampleBox> {
    let mut entries = Vec::new();
    for run in timing_runs(durations) {
        let (sample_count, sample_delta) = run?;
        entries.push(SttsEntry {
            sample_count,
            sample_delta,
        });
    }
    Ok(TimeToSampleBox {
        full_header: FullBoxHeader::new(0, 0),
        entries,
    })
}

fn rle_ctts(negative: bool, offsets: &[i64]) -> Mp4AdapterResult<CompositionOffsetBox> {
    let version = u8::from(negative);
    let mut entries = if negative {
        CttsEntries::V1(Vec::new())
    } else {
        CttsEntries::V0(Vec::new())
    };
    for run in timing_runs(offsets) {
        let (sample_count, offset) = run?;
        let invalid = |_| {
            Mp4AdapterError::InvalidSampleTable(format!(
                "composition offset {offset} does not fit ctts v{version}"
            ))
        };
        match &mut entries {
            CttsEntries::V0(v) => v.push(CttsEntryV0 {
                sample_count,
                sample_offset: u32::try_from(offset).map_err(invalid)?,
            }),
            CttsEntries::V1(v) => v.push(CttsEntryV1 {
                sample_count,
                sample_offset: i32::try_from(offset).map_err(invalid)?,
            }),
        }
    }
    Ok(CompositionOffsetBox {
        full_header: FullBoxHeader::new(version, 0),
        entries,
    })
}

/// One indexed ISO BMFF sample to copy into a new movie. The original clock
/// supplies the terminal duration, while DTS/PTS include edits and any
/// alignment already applied by the segmented client.
pub struct RemuxSample {
    /// Resolved, per-sample properties. Only verified AV2 file copy can carry these.
    pub visual_groups: Option<std::sync::Arc<crate::inventory::SampleVisualGroups>>,
    /// Bound SAP memberships, independent of the closed random access flag.
    pub sap_groups: Option<crate::inventory::SampleSapGroups>,
    pub payload: Bytes,
    pub clock: SampleClock,
    pub dts_ns: u64,
    pub pts_ns: u64,
    pub is_sync: bool,
    pub presentation: Option<AudioPresentation>,
}

/// A unit-rate edit over the selected physical video samples. The origin is
/// their earliest composition time, which need not be the first decoded CTS.
/// Earlier pictures are kept for decoder pre-roll, without becoming visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoPresentation {
    skip_ns: u64,
    span_ns: NonZeroU64,
    // Untrimmed extent of the selected pictures, in output media ticks.
    // Remux knows this even when the last STTS delta is arbitrary.
    pub(crate) media_span: Option<NonZeroU64>,
}

impl VideoPresentation {
    const SECOND: u64 = 1_000_000_000;

    /// Check the media-side boundary independently of the output writer.
    pub fn try_new(skip_ns: u64, span_ns: u64) -> Mp4AdapterResult<Self> {
        let span_ns = NonZeroU64::new(span_ns).ok_or_else(|| {
            Mp4AdapterError::InvalidSampleTable("video edit has no visible time".into())
        })?;
        skip_ns.checked_add(span_ns.get()).ok_or_else(|| {
            Mp4AdapterError::InvalidSampleTable(
                "video edit end exceeds the nanosecond clock".into(),
            )
        })?;
        if !(u128::from(skip_ns) * u128::from(VIDEO_TIMESCALE))
            .is_multiple_of(u128::from(Self::SECOND))
        {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "video edit start falls between output media ticks".into(),
            ));
        }
        Ok(Self {
            skip_ns,
            span_ns,
            media_span: None,
        })
    }

    /// Audio contributes its output sample rate and the absolute difference,
    /// in ns, between the first audible and the first visible timestamps.
    /// Preserve both media clocks without rounding the duration or the delay.
    pub fn movie_timescale(self, audio: Option<(NonZeroU32, u64)>) -> Mp4AdapterResult<NonZeroU32> {
        let (base, delay) = audio.map_or((MOVIE_TIMESCALE, 0), |(rate, delay)| (rate.get(), delay));
        let common = gcd(Self::SECOND, gcd(self.span_ns.get(), delay));
        let needed = Self::SECOND / common;
        let scale = u64::from(base) / gcd(u64::from(base), needed) * needed;
        let scale = u32::try_from(scale)
            .ok()
            .and_then(NonZeroU32::new)
            .ok_or_else(|| {
                Mp4AdapterError::InvalidSampleTable(
                    "video edit and audio delay require an unrepresentable movie timescale".into(),
                )
            })?;
        if u128::from(self.span_ns.get().max(delay)) * u128::from(scale.get())
            / u128::from(Self::SECOND)
            > u128::from(u64::MAX)
        {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "video edit exceeds the movie clock".into(),
            ));
        }
        Ok(scale)
    }

    pub(super) fn check_span(self, span_ticks: u128) -> Mp4AdapterResult<()> {
        if u128::from(self.skip_ns + self.span_ns.get()) * u128::from(VIDEO_TIMESCALE)
            > span_ticks * u128::from(Self::SECOND)
        {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "video edit extends beyond the selected composition interval".into(),
            ));
        }
        Ok(())
    }

    fn apply(self, plan: &mut PreparedTrackTiming) -> Mp4AdapterResult<()> {
        self.check_span(plan.span_ticks)?;
        let overflow = || {
            Mp4AdapterError::InvalidSampleTable("video edit exceeds the output media clock".into())
        };
        let skip =
            u128::from(self.skip_ns) * u128::from(VIDEO_TIMESCALE) / u128::from(Self::SECOND);
        plan.media_time = plan
            .media_time
            .checked_add(i64::try_from(skip).map_err(|_| overflow())?)
            .ok_or_else(overflow)?;
        plan.first_pts_ns = plan
            .first_pts_ns
            .checked_add(i128::from(self.skip_ns))
            .ok_or_else(overflow)?;
        Ok(())
    }
}

struct PreparedTrackTiming {
    timings: SampleTimings,
    timescale: NonZeroU32,
    // mdhd covers the entire composition timeline, before applying elst.
    media_end: u64,
    first_pts_ns: i128,
    media_time: i64,
    span_ticks: u128,
}

fn prepare_track_timing(
    samples: &[StdSampleRecord],
    first_dts_ns: u64,
    fallback_dur: u32,
    timescale: NonZeroU32,
    media_span: Option<NonZeroU64>,
) -> Mp4AdapterResult<PreparedTrackTiming> {
    let overflow = || Mp4AdapterError::InvalidSampleTable("track presentation overflow".into());
    let sample_points: Vec<(u64, i64, Option<u32>)> = samples
        .iter()
        .map(|s| (s.dts_ticks, s.pts_ticks, s.intrinsic_duration_ticks))
        .collect();
    let mut timings = compute_sample_timings(&sample_points, fallback_dur, None)?;
    let (first, end) = timings.presentation_bounds(media_span)?;
    let first_offset_ns = rescale_signed_ticks_to_ns(first, timescale)?;
    let first_pts_ns = i128::from(first_dts_ns)
        .checked_add(first_offset_ns)
        .ok_or_else(overflow)?;
    let span_ticks =
        u128::try_from(end.checked_sub(first).ok_or_else(overflow)?).map_err(|_| overflow())?;

    let media_time = if first < 0 {
        if let Some((_, offsets)) = timings.ctts.take() {
            let mut shifted = Vec::with_capacity(offsets.len());
            let mut any_nonzero = false;
            let mut any_negative = false;
            for offset in offsets {
                let adj = i128::from(offset)
                    .checked_sub(first)
                    .and_then(|v| i64::try_from(v).ok())
                    .ok_or_else(overflow)?;
                if adj != 0 {
                    any_nonzero = true;
                }
                if adj < 0 {
                    any_negative = true;
                }
                shifted.push(adj);
            }
            timings.ctts = any_nonzero.then_some((any_negative, shifted));
        }
        0
    } else {
        i64::try_from(first).map_err(|_| overflow())?
    };

    Ok(PreparedTrackTiming {
        timings,
        timescale,
        media_end: u64::try_from(i128::from(media_time) + (end - first)).map_err(|_| overflow())?,
        first_pts_ns,
        media_time,
        span_ticks,
    })
}

enum TrackEdit {
    None,
    Audio,
    Video(VideoPresentation),
}

/// An edit is a presentation interval. Decode duration alone can cut off
/// delayed pictures, and the last decoded picture need not be the last shown.
fn track_presentation(
    plan: &PreparedTrackTiming,
    movie_first_pts_ns: i128,
    movie_scale: NonZeroU32,
    edit: TrackEdit,
) -> Mp4AdapterResult<(u64, Option<EditBox>)> {
    let overflow = || Mp4AdapterError::InvalidSampleTable("track presentation overflow".into());
    let delay = presentation_delay(plan.first_pts_ns, movie_first_pts_ns, movie_scale)?;
    let media_time = plan.media_time;
    let duration = match edit {
        TrackEdit::Video(video) => {
            u128::from(video.span_ns.get()) * u128::from(movie_scale.get())
                / u128::from(VideoPresentation::SECOND)
        }
        _ => (plan.span_ticks * u128::from(movie_scale.get()))
            .div_ceil(u128::from(plan.timescale.get())),
    };
    let duration = u64::try_from(duration).map_err(|_| overflow())?;
    let total = delay.checked_add(duration).ok_or_else(overflow)?;
    if delay == 0 && media_time == 0 && matches!(edit, TrackEdit::None) {
        return Ok((total, None));
    }
    Ok((total, Some(edit_box(delay, duration, media_time))))
}

fn write_mdat_header_64<W: Write>(writer: &mut W, total_box_size: u64) -> Mp4AdapterResult<()> {
    let mut header = [0u8; 16];
    header[0..4].copy_from_slice(&1u32.to_be_bytes());
    header[4..8].copy_from_slice(FourCC::MDAT.as_bytes());
    header[8..16].copy_from_slice(&total_box_size.to_be_bytes());
    writer.write_all(&header)?;
    Ok(())
}

// The colour track owns the media interval and edit. Each track retains
// its own decode-to-composition mapping, sync samples and chunk layout.
struct VideoTiming {
    tkhd: TrackHeaderBox,
    mdhd: MediaHeaderBox,
    edts: Option<EditBox>,
    stts: TimeToSampleBox,
    ctts: Option<CompositionOffsetBox>,
}

impl VideoTiming {
    fn new(
        tkhd: TrackHeaderBox,
        mdhd: MediaHeaderBox,
        edts: Option<EditBox>,
        timings: SampleTimings,
    ) -> Mp4AdapterResult<Self> {
        Ok(Self {
            tkhd,
            mdhd,
            edts,
            stts: rle_stts(&timings.durations)?,
            ctts: timings
                .ctts
                .map(|(neg, offs)| rle_ctts(neg, &offs))
                .transpose()?,
        })
    }

    fn track(
        self,
        samples: &[StdSampleRecord],
        entries: Vec<SampleEntry>,
        colour_id: Option<u32>,
        visual: super::visual::VisualTables,
    ) -> Mp4AdapterResult<TrackBox> {
        let (sbgp, sgpd) = visual.finish(samples.iter().map(|s| s.visual));
        let tref = colour_id.map(|id| TrackReferenceBox {
            references: vec![TrackReferenceTypeBox {
                reference_type: FourCC::CDSC,
                track_ids: vec![id],
            }],
        });
        let hdlr = if colour_id.is_some() {
            HandlerBox {
                handler_type: HandlerType::AuxiliaryVideo,
                ..HandlerBox::video("AlphaHandler")
            }
        } else {
            HandlerBox::video("VideoHandler")
        };
        let sizes: Vec<u32> = samples.iter().map(|s| s.size).collect();
        let offsets: Vec<u64> = samples.iter().map(|s| s.file_offset).collect();
        let stss = sync_sample_box(samples)?;

        Ok(TrackBox {
            tkhd: self.tkhd,
            tref,
            trgr: None,
            edts: self.edts,
            mdia: MediaBox {
                mdhd: self.mdhd,
                hdlr,
                minf: MediaInformationBox {
                    media_header: None,
                    dinf: None,
                    stbl: SampleTableBox {
                        stsd: SampleDescriptionBox {
                            full_header: FullBoxHeader::new(0, 0),
                            entries,
                        },
                        stts: self.stts,
                        ctts: self.ctts,
                        stsc: rle_stsc(samples),
                        stsz: SampleSizeBox {
                            full_header: FullBoxHeader::new(0, 0),
                            mode: SampleSizeMode::Variable(sizes),
                        },
                        stco: ChunkOffsetBox {
                            full_header: FullBoxHeader::new(0, 0),
                            offsets,
                        },
                        stss,
                        sdtp: None,
                        sbgp,
                        sgpd,
                        saiz: Vec::new(),
                        saio: Vec::new(),
                        senc: None,
                    },
                },
            },
            udta: None,
            meta: None,
        })
    }
}

#[derive(Default)]
struct AuxiliaryTrack {
    validator: Av2PairValidator,
    entries: Vec<SampleEntry>,
    samples: Vec<StdSampleRecord>,
}

enum VideoMode {
    Standard,
    File(Box<Av2FileValidator>),
    Paired(Box<AuxiliaryTrack>),
    // Write + Seek cannot truncate a partially transferred sample.
    WriteFailed,
}

impl VideoMode {
    fn check(&self, standard_video: bool) -> Mp4AdapterResult<()> {
        match self {
            Self::WriteFailed => Err(Mp4AdapterError::InvalidSampleTable(
                "incomplete AV2 sample write".into(),
            )),
            Self::File(_) | Self::Paired(_) if standard_video => {
                Err(Mp4AdapterError::UnsupportedCodec(
                    "cannot mix AV2 file or paired samples with standard video".into(),
                ))
            }
            _ => Ok(()),
        }
    }
}

/// Seekable standard ISO BMFF MP4 muxer (`ftyp` + 64-bit `mdat` + finalized trailing `moov`).
///
/// Streams sample payloads straight to `mdat` as [`MediaFrame`]s arrive, records compact sample
/// tables in memory, and finalizes the `mdat` 64-bit size header plus `moov` box on [`finish`].
pub struct Mp4Muxer<W: Write + Seek> {
    writer: W,
    mdat_box_offset: u64,
    mdat_payload_bytes: u64,
    bytes_written: u64,
    header_written: bool,

    video_cfg: Option<MuxVideoConfig>,
    av2: Av2Track,
    av2_clock: super::av2::Av2FileClock,
    video_mode: VideoMode,
    pair_layout: Option<Av2PairLayout>,
    video_entries: Vec<SampleEntry>,
    // None means a validated description has no committed sample yet.
    video_active_desc_index: Option<NonZeroU32>,
    video_dimensions: (u32, u32),
    audio_cfg: Option<MuxAudioConfig>,
    audio_entries: Vec<SampleEntry>,
    audio_active_desc_index: NonZeroU32,
    video_first_dts_ns: Option<u64>,
    audio_first_dts_ns: Option<u64>,
    audio_presentation: Option<AudioEdit>,
    video_presentation: Option<VideoPresentation>,
    video_last_dts_ticks: u64,
    video_cadence: Cadence,
    audio_last_dts_ticks: u64,
    video_samples: Vec<StdSampleRecord>,
    audio_samples: Vec<StdSampleRecord>,
    pending_video: VecDeque<(VideoFrameInfo, Bytes)>,
    pending_audio: VecDeque<(AudioFrameInfo, Bytes)>,
    pending_bytes: usize,
}

impl<W: Write + Seek> Mp4Muxer<W> {
    pub fn new(writer: W) -> Self {
        Self::new_with_av2_entry(writer, Av2SampleEntryKind::Av02)
    }

    /// AV2-ISOBMFF draft §3.2. By default the sequence is in av2C. Select
    /// au02 to carry it inside the random-access samples instead.
    pub fn new_with_av2_entry(writer: W, kind: Av2SampleEntryKind) -> Self {
        let one = NonZeroU32::new(1).expect("non-zero");
        Self {
            writer,
            mdat_box_offset: 0,
            mdat_payload_bytes: 0,
            bytes_written: 0,
            header_written: false,
            video_cfg: None,
            av2: Av2Track::new(kind),
            av2_clock: super::av2::Av2FileClock::default(),
            video_mode: VideoMode::Standard,
            pair_layout: None,
            video_entries: Vec::new(),
            video_active_desc_index: None,
            video_dimensions: (0, 0),
            audio_cfg: None,
            audio_entries: Vec::new(),
            audio_active_desc_index: one,
            video_first_dts_ns: None,
            audio_first_dts_ns: None,
            audio_presentation: None,
            video_presentation: None,
            video_last_dts_ticks: 0,
            video_cadence: Cadence::default(),
            audio_last_dts_ticks: 0,
            video_samples: Vec::new(),
            audio_samples: Vec::new(),
            pending_video: VecDeque::new(),
            pending_audio: VecDeque::new(),
            pending_bytes: 0,
        }
    }

    /// Retain the selected physical video, including pre-roll, while
    /// presenting only the specified composition interval in the movie.
    pub fn with_video_presentation(mut self, edit: VideoPresentation) -> Self {
        self.video_presentation = Some(edit);
        self
    }

    /// Preserve the common source display transform in both AV2 track
    /// headers. The caller checks layout equality before associating tracks.
    /// Standalone video and audio have no auxiliary layout.
    pub fn with_av2_pair_layout(mut self, layout: Av2PairLayout) -> Self {
        self.pair_layout = Some(layout);
        self
    }

    fn file_type(video_brand: FourCC) -> Mp4AdapterResult<Bytes> {
        let ftyp = FileTypeBox {
            major_brand: FourCC::ISOM,
            minor_version: 0x200,
            compatible_brands: vec![FourCC::ISOM, FourCC::ISO2, video_brand, FourCC::MP41],
        };
        Ok(encode_box(FourCC::FTYP, &ftyp)?)
    }

    fn ensure_file_header(&mut self) -> Mp4AdapterResult<()> {
        if self.header_written {
            return Ok(());
        }
        let ftyp_bytes = Self::file_type(FourCC::AVC1)?;
        self.writer.write_all(&ftyp_bytes)?;
        self.mdat_box_offset = ftyp_bytes.len() as u64;
        write_mdat_header_64(&mut self.writer, 16)?;
        self.bytes_written = self.mdat_box_offset + 16;
        self.header_written = true;
        Ok(())
    }

    fn reserve_pending(&mut self, count: usize, limit: usize, size: usize) -> Mp4AdapterResult<()> {
        if count >= limit || size > DEFAULT_MAX_FRAGMENT_BYTES - self.pending_bytes {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "samples waiting for track configuration exceeded the buffering limit".into(),
            ));
        }
        self.pending_bytes += size;
        Ok(())
    }

    fn write_configured_video_sample(
        &mut self,
        info: &VideoFrameInfo,
        payload: &Bytes,
    ) -> Mp4AdapterResult<()> {
        let description = match self.video_active_desc_index {
            Some(index) => index,
            None => u32::try_from(self.video_entries.len())
                .ok()
                .and_then(|n| n.checked_add(1))
                .and_then(NonZeroU32::new)
                .ok_or_else(|| {
                    Mp4AdapterError::InvalidSampleTable("too many video descriptions".into())
                })?,
        };
        self.write_video_sample(
            info,
            payload,
            description,
            info.timestamp.decode_duration_ns(),
        )?;
        // A header alone does not commit a new stsd entry or enlarge tkhd.
        if self.video_active_desc_index.is_none() {
            let cfg = self.video_cfg.take().expect("configured video sample");
            self.commit_video_description(description, cfg);
        }
        Ok(())
    }

    fn write_video_sample(
        &mut self,
        info: &VideoFrameInfo,
        payload: &Bytes,
        description: NonZeroU32,
        duration_ns: Option<NonZeroU64>,
    ) -> Mp4AdapterResult<()> {
        let dts_ns = info.timestamp.dts();
        let track_start_ns = self.video_first_dts_ns.unwrap_or(dts_ns);
        let duration = super::timing::VideoDuration::checked(dts_ns, duration_ns)?
            .map(|duration| duration.ticks(track_start_ns, dts_ns));
        let mut av2_clock = self.av2_clock;
        let (dts_ticks, pts_ticks) = if info.codec_id == VideoCodecCommon::AV2 {
            av2_clock.advance(
                track_start_ns,
                self.video_first_dts_ns.map(|_| self.video_last_dts_ticks),
                self.av2.file_monotonic()?,
                dts_ns,
                info.timestamp.pts(),
            )?
        } else {
            let dts = rescale_ns_to_ticks(dts_ns.saturating_sub(track_start_ns), VIDEO_TIMESCALE);
            let pts = video_composition_tick(track_start_ns, info.timestamp.pts());
            (dts.max(self.video_last_dts_ticks), pts)
        };

        let size = u32::try_from(payload.len()).map_err(|_| {
            Mp4AdapterError::InvalidSampleTable("video sample exceeds 4 GiB".to_owned())
        })?;
        self.write_video_record(
            dts_ns,
            payload,
            StdSampleRecord {
                file_offset: 0,
                size,
                dts_ticks,
                pts_ticks,
                is_sync: info.frame_type == FrameType::KeyFrame,
                intrinsic_duration_ticks: duration,
                sample_description_index: description,
                visual: Default::default(),
            },
        )?;
        self.av2_clock = av2_clock;
        Ok(())
    }

    fn write_video_record(
        &mut self,
        dts_ns: u64,
        payload: &Bytes,
        mut record: StdSampleRecord,
    ) -> Mp4AdapterResult<()> {
        self.ensure_file_header()?;
        record.file_offset = self.bytes_written;
        let end = self
            .bytes_written
            .checked_add(u64::from(record.size))
            .ok_or_else(|| {
                Mp4AdapterError::InvalidSampleTable("video file size overflow".into())
            })?;
        self.writer.write_all(payload)?;
        self.video_first_dts_ns.get_or_insert(dts_ns);
        self.video_last_dts_ticks = record.dts_ticks;
        self.video_cadence = self.video_cadence.after(dts_ns, None).0;
        self.mdat_payload_bytes += u64::from(record.size);
        self.bytes_written = end;
        self.video_samples.push(record);
        Ok(())
    }

    fn commit_video_description(&mut self, index: NonZeroU32, cfg: MuxVideoConfig) {
        self.video_dimensions.0 = self.video_dimensions.0.max(cfg.width);
        self.video_dimensions.1 = self.video_dimensions.1.max(cfg.height);
        if index.get() as usize > self.video_entries.len() {
            self.video_entries.push(cfg.entry.clone());
        }
        self.video_active_desc_index = Some(index);
        self.video_cfg = Some(cfg);
    }

    fn write_av2_sample(
        &mut self,
        info: &VideoFrameInfo,
        prepared: Prepared,
    ) -> Mp4AdapterResult<()> {
        let Prepared {
            payload,
            description,
            continuation,
        } = prepared;
        let index = if let Some(cfg) = description.as_ref() {
            let slot = self.av2.file_slot(&self.video_entries, &cfg.entry);
            u32::try_from(slot)
                .ok()
                .and_then(|n| n.checked_add(1))
                .and_then(NonZeroU32::new)
                .ok_or_else(|| {
                    Mp4AdapterError::InvalidSampleTable("AV2 description index overflow".into())
                })?
        } else {
            self.video_active_desc_index
                .ok_or(Mp4AdapterError::Av2ConfigurationMismatch)?
        };
        self.write_video_sample(info, &payload, index, continuation.duration_ns)?;
        if let Some(cfg) = description {
            if index.get() as usize > self.video_entries.len() {
                self.av2.commit_file_slot(self.video_entries.len());
            }
            self.commit_video_description(index, cfg);
        }
        self.av2.commit(continuation);
        Ok(())
    }

    fn write_audio_sample(
        &mut self,
        info: &AudioFrameInfo,
        payload: &Bytes,
    ) -> Mp4AdapterResult<()> {
        let acfg = self.audio_cfg.as_ref().ok_or_else(|| {
            Mp4AdapterError::InvalidSampleTable("missing audio config".to_owned())
        })?;
        let timescale = acfg.timescale.get();
        let packet = acfg.validate_sample(payload)?;
        let edit = acfg.audio_edit(info)?;
        let intrinsic_ticks = acfg.sample_ticks(info, packet.ticks);
        let size = u32::try_from(payload.len()).map_err(|_| {
            Mp4AdapterError::InvalidSampleTable("audio sample exceeds 4 GiB".to_owned())
        })?;
        let track_start_ns = self.audio_first_dts_ns.unwrap_or(info.timestamp_nano);
        let rel_dts_ns = info.timestamp_nano.saturating_sub(track_start_ns);
        let dts_ticks = rescale_ns_to_ticks(rel_dts_ns, timescale).max(self.audio_last_dts_ticks);
        let pts_ticks = i64::try_from(dts_ticks).map_err(|_| {
            Mp4AdapterError::InvalidSampleTable(
                "audio sample timestamp exceeds i64 ticks".to_owned(),
            )
        })?;
        self.ensure_file_header()?;
        let file_offset = self.bytes_written;
        self.writer.write_all(payload)?;
        // The file's moov is still private. Update this description only
        // after its sample has actually reached mdat.
        if let Some(next) = packet.raised_peak {
            let active = self.audio_active_desc_index.get() as usize - 1;
            self.audio_entries[active] = next.entry.clone();
            self.audio_cfg = Some(*next);
        }
        if self.audio_samples.is_empty() {
            self.audio_presentation = edit;
        } else if edit.is_some() {
            // A concatenation is no longer the original finite sequence.
            self.audio_presentation = None;
        }
        self.audio_first_dts_ns = Some(track_start_ns);
        self.audio_last_dts_ticks = dts_ticks;
        self.mdat_payload_bytes += u64::from(size);
        self.bytes_written += u64::from(size);
        self.audio_samples.push(StdSampleRecord {
            file_offset,
            size,
            dts_ticks,
            pts_ticks,
            is_sync: packet.is_sync,
            intrinsic_duration_ticks: Some(intrinsic_ticks),
            sample_description_index: self.audio_active_desc_index,
            visual: Default::default(),
        });
        Ok(())
    }

    // The first pending sample pins the codec and layer until a matching
    // configuration arrives. Reject a conflicting input before writing mdat.
    fn check_pending_video(
        &self,
        codec: VideoCodecCommon,
        layer: Option<&str>,
    ) -> Mp4AdapterResult<()> {
        if let Some((first, _)) = self.pending_video.front() {
            require_codec(first.codec_id, codec)?;
            if first.layer_id.as_deref() != layer {
                return Err(Mp4AdapterError::UnsupportedCodec(
                    "pending MP4 video belongs to a different layer".into(),
                ));
            }
        }
        Ok(())
    }

    /// Copy one synchronous AV2 colour and auxiliary sample pair verbatim.
    /// A failed validation leaves both tracks untouched. A transfer failure
    /// prevents finalizing a file that might contain half of a pair.
    pub fn write_av2_pair(&mut self, pair: Av2PairSample<'_>) -> Mp4AdapterResult<()> {
        self.video_mode.check(false)?;
        let mut prepared = match &self.video_mode {
            VideoMode::Standard => {
                if self.av2.configured()
                    || self.video_cfg.is_some()
                    || !self.pending_video.is_empty()
                {
                    return Err(Mp4AdapterError::UnsupportedCodec(
                        "cannot mix paired AV2 and standalone video".into(),
                    ));
                }
                Av2PairValidator::default().prepare(&pair)?
            }
            VideoMode::File(_) => {
                return Err(Mp4AdapterError::UnsupportedCodec(
                    "cannot mix paired AV2 and standalone video".into(),
                ));
            }
            VideoMode::Paired(track) => track.validator.prepare(&pair)?,
            VideoMode::WriteFailed => unreachable!("checked file state"),
        };
        let overflow =
            || Mp4AdapterError::InvalidSampleTable("AV2 sample or file size overflow".into());
        let size = u32::try_from(pair.colour.payload.len()).map_err(|_| overflow())?;
        let alpha_size = u32::try_from(pair.alpha.payload.len()).map_err(|_| overflow())?;
        let total = u64::from(size) + u64::from(alpha_size);
        let mut track = match std::mem::replace(&mut self.video_mode, VideoMode::WriteFailed) {
            VideoMode::Paired(track) => track,
            VideoMode::Standard => Box::<AuxiliaryTrack>::default(),
            VideoMode::File(_) | VideoMode::WriteFailed => unreachable!("checked file state"),
        };
        self.ensure_file_header()?;
        let end = self.bytes_written.checked_add(total).ok_or_else(overflow)?;
        self.writer.write_all(&pair.colour.payload)?;
        self.writer.write_all(&pair.alpha.payload)?;

        let (dts_ticks, pts_ticks, alpha_pts_ticks) = prepared.ticks();
        let colour = StdSampleRecord {
            file_offset: self.bytes_written,
            size,
            dts_ticks,
            pts_ticks,
            is_sync: pair.colour.is_sync,
            // The common terminal delta depends on both presentation orders.
            intrinsic_duration_ticks: None,
            sample_description_index: prepared.colour.slot,
            visual: prepared.colour.visual.indices(),
        };
        track.samples.push(StdSampleRecord {
            file_offset: self.bytes_written + u64::from(size),
            size: alpha_size,
            pts_ticks: alpha_pts_ticks,
            is_sync: pair.alpha.is_sync,
            sample_description_index: prepared.alpha.slot,
            visual: prepared.alpha.visual.indices(),
            ..colour
        });
        self.video_samples.push(colour);
        self.video_first_dts_ns.get_or_insert(pair.colour.dts_ns);
        self.video_last_dts_ticks = dts_ticks;
        self.video_cadence = self.video_cadence.after(pair.colour.dts_ns, None).0;
        self.mdat_payload_bytes += total;
        self.bytes_written = end;

        if let Some(cfg) = prepared.colour.description.take() {
            self.commit_video_description(prepared.colour.slot, cfg);
        }
        if let Some(cfg) = prepared.alpha.description.take()
            && prepared.alpha.slot.get() as usize > track.entries.len()
        {
            track.entries.push(cfg.entry);
        }
        track.validator.commit(prepared);
        self.video_mode = VideoMode::Paired(track);
        Ok(())
    }

    /// Copy a complete, clear single-track AV2 sample without rewriting
    /// its payload or stsd entry. Pass a transport configuration when one
    /// exists. Use this path for every video sample of the selection, never
    /// for either member of an associated colour and alpha pair.
    pub fn write_av2_file_sample(
        &mut self,
        entry: &Av2FileRemuxEntry,
        expected: Option<&MediaFrame>,
        source_offset: u64,
        sample: RemuxSample,
    ) -> Mp4AdapterResult<()> {
        self.video_mode.check(false)?;
        let mixed = || {
            Mp4AdapterError::UnsupportedCodec(
                "AV2 file copy requires one standalone video track".into(),
            )
        };
        if self.pair_layout.is_some() {
            return Err(mixed());
        }
        let mut prepared = match &self.video_mode {
            VideoMode::Standard
                if !self.av2.configured()
                    && self.video_cfg.is_none()
                    && self.pending_video.is_empty() =>
            {
                Av2FileValidator::default().prepare(entry, expected, source_offset, &sample)?
            }
            VideoMode::File(track) => track.prepare(entry, expected, source_offset, &sample)?,
            _ => return Err(mixed()),
        };
        // All semantic checks precede I/O. Once any bytes may have reached
        // the writer, an error is terminal for this movie.
        let mut track = match std::mem::replace(&mut self.video_mode, VideoMode::WriteFailed) {
            VideoMode::Standard => Box::<Av2FileValidator>::default(),
            VideoMode::File(track) => track,
            _ => unreachable!("checked file state"),
        };
        self.write_video_record(
            sample.dts_ns,
            &sample.payload,
            StdSampleRecord {
                file_offset: 0,
                size: prepared.size,
                dts_ticks: prepared.dts_ticks,
                pts_ticks: prepared.pts_ticks,
                is_sync: sample.is_sync,
                intrinsic_duration_ticks: Some(prepared.duration),
                sample_description_index: prepared.slot,
                visual: prepared.visual.indices(),
            },
        )?;
        if let Some(cfg) = prepared.description.take() {
            self.commit_video_description(prepared.slot, cfg);
        }
        track.commit(prepared);
        self.video_mode = VideoMode::File(track);
        Ok(())
    }

    /// Select the original AV2 sample entry and its active configuration
    /// before copying samples with [Self::write_sample]. A description
    /// change takes effect only at a validated closed random access point.
    pub fn write_av2_remux_config(
        &mut self,
        entry: &Av2RemuxEntry,
        header: &MediaFrame,
    ) -> Mp4AdapterResult<()> {
        self.video_mode.check(true)?;
        let (config, layer) = entry.checked(header)?;
        self.check_pending_video(VideoCodecCommon::AV2, layer)?;
        if self.av2.other_layer(layer) {
            return Err(Mp4AdapterError::Av2ConfigurationMismatch);
        }
        if let Some(current) = &self.video_cfg {
            require_codec(current.codec, VideoCodecCommon::AV2)?;
        }
        self.av2.configure_source(entry, config, layer)
    }

    /// Remux an access unit with its original sample description. Supply
    /// each effective configuration through [Self::write_frame] or
    /// [Self::write_av2_remux_config] before its samples.
    /// Preserve bytes verbatim unless NAL lengths require normalization.
    pub fn write_sample(
        &mut self,
        config: &MediaFrame,
        sample: RemuxSample,
    ) -> Mp4AdapterResult<()> {
        self.video_mode
            .check(matches!(config, MediaFrame::VideoConfig { .. }))?;
        if sample.visual_groups.is_some() || sample.sap_groups.is_some() {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "sample groups require validated AV2 file copy".into(),
            ));
        }
        let missing =
            || Mp4AdapterError::InvalidSampleTable("missing active sample description".into());
        match config {
            MediaFrame::VideoConfig {
                config, layer_id, ..
            } => {
                let codec = VideoCodecCommon::from(config.as_ref());
                let frame_type = if sample.is_sync {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                };
                let info = VideoFrameInfo::new(
                    codec,
                    frame_type,
                    MediaFrameTimestamp::new(sample.pts_ns, sample.dts_ns)
                        .with_decode_duration_ns(crate::timeline::video_duration_ns(sample.clock)),
                );
                if let VideoConfig::Av2(expected) = config.as_ref() {
                    if self.av2.other_layer(layer_id.as_deref()) {
                        return Err(missing());
                    }
                    let prepared = self.av2.prepare_raw(
                        expected,
                        sample.payload,
                        sample.clock,
                        &info,
                        self.video_cfg.as_ref(),
                    )?;
                    return self.write_av2_sample(&info, prepared);
                }
                let active = self
                    .video_cfg
                    .as_ref()
                    .filter(|a| a.selected_layer == *layer_id)
                    .ok_or_else(missing)?;
                require_codec(active.codec, codec)?;
                if codec == VideoCodecCommon::VP8 {
                    crate::track::validate_vp8_sample(&sample.payload)?;
                }
                let payload = match config.nalu_length_size() {
                    Some(len_bytes) if len_bytes != 4 => {
                        let unit = codec_common::video::reader::parse_nal_units_zero_copy(
                            sample.payload,
                            codec,
                            wire_codec::NaluPackaging::LengthPrefixed { len_bytes },
                        )?;
                        encode_video_sample_payload(codec, &unit)?
                    }
                    _ => sample.payload,
                };
                self.write_configured_video_sample(&info, &payload)
            }
            MediaFrame::AudioConfig {
                config,
                audio_format,
                ..
            } => {
                let codec = AudioCodecCommon::from(config.as_ref());
                require_codec(self.audio_cfg.as_ref().ok_or_else(missing)?.codec, codec)?;
                let mut info = AudioFrameInfo::new(
                    codec,
                    FrameType::CodedFrames,
                    audio_format.sample_rate,
                    audio_format.sample_format,
                    audio_format.channels,
                    sample.dts_ns,
                );
                info.duration_nano = NonZeroU64::new(crate::timeline::u_ticks_to_ns(
                    u64::from(sample.clock.duration),
                    sample.clock.timescale,
                ));
                info.presentation = sample.presentation;
                self.write_audio_sample(&info, &sample.payload)
            }
            _ => Err(missing()),
        }
    }

    /// Push one [`MediaFrame`] into the muxer.
    pub fn write_frame(&mut self, frame: &MediaFrame) -> Mp4AdapterResult<()> {
        self.video_mode.check(matches!(
            frame,
            MediaFrame::VideoConfig { .. } | MediaFrame::Video { .. }
        ))?;
        match frame {
            MediaFrame::VideoConfig {
                config, layer_id, ..
            } => {
                if self.av2.other_layer(layer_id.as_deref()) {
                    return Ok(());
                }
                if let Some(existing) = &self.video_cfg
                    && existing.selected_layer.as_deref() != layer_id.as_deref()
                {
                    return Ok(());
                }
                let next_codec = VideoCodecCommon::from(config.as_ref());
                self.check_pending_video(next_codec, layer_id.as_deref())?;
                if let VideoConfig::Av2(expected) = config.as_ref() {
                    if let Some(existing) = &self.video_cfg {
                        require_codec(existing.codec, next_codec)?;
                    }
                    return self
                        .av2
                        .configure(expected, layer_id.clone(), false)
                        .map(drop);
                }
                if self.av2.configured() {
                    require_codec(VideoCodecCommon::AV2, next_codec)?;
                }
                let (entry, width, height, _) = encode_video_sample_entry(config)?;
                if !self.video_samples.is_empty()
                    && let Some(existing) = &self.video_cfg
                {
                    require_codec(existing.codec, next_codec)?;
                }
                self.video_active_desc_index = self
                    .video_entries
                    .iter()
                    .position(|e| *e == entry)
                    .and_then(|pos| NonZeroU32::new((pos + 1) as u32));
                self.video_cfg = Some(MuxVideoConfig {
                    codec: next_codec,
                    entry,
                    width,
                    height,
                    selected_layer: layer_id.clone(),
                    cenc_params: None,
                });
                while let Some((info, payload)) = self.pending_video.pop_front() {
                    self.pending_bytes -= payload.len();
                    self.write_configured_video_sample(&info, &payload)?;
                }
            }
            MediaFrame::AudioConfig { config, .. } => {
                let acfg = build_mux_audio_config(config)?;
                if let Some((first, _)) = self.pending_audio.front() {
                    require_codec(first.codec_id, acfg.codec)?;
                    for (info, payload) in &self.pending_audio {
                        acfg.audio_edit(info)?;
                        acfg.validate_sample(payload)?;
                    }
                }
                if self.audio_samples.is_empty() {
                    self.audio_entries.clear();
                    self.audio_entries.push(acfg.entry.clone());
                    self.audio_active_desc_index = NonZeroU32::new(1).expect("non-zero");
                    self.audio_cfg = Some(acfg);
                    while let Some((info, payload)) = self.pending_audio.pop_front() {
                        self.pending_bytes -= payload.len();
                        self.write_audio_sample(&info, &payload)?;
                    }
                } else {
                    if let Some(existing) = &self.audio_cfg {
                        require_codec(existing.codec, acfg.codec)?;
                        if existing.codec == AudioCodecCommon::EAC3 && existing.covers(&acfg) {
                            return Ok(());
                        }
                        if existing.timescale != acfg.timescale {
                            return Err(Mp4AdapterError::UnsupportedCodec(format!(
                                "incompatible mid-stream audio timescale change ({} -> {})",
                                existing.timescale, acfg.timescale
                            )));
                        }
                    }
                    if let Some(pos) = self.audio_entries.iter().position(|e| *e == acfg.entry) {
                        self.audio_active_desc_index =
                            NonZeroU32::new((pos + 1) as u32).expect("non-zero");
                    } else {
                        self.audio_entries.push(acfg.entry.clone());
                        self.audio_active_desc_index =
                            NonZeroU32::new(self.audio_entries.len() as u32).expect("non-zero");
                    }
                    self.audio_cfg = Some(acfg);
                }
            }
            MediaFrame::Video {
                frame_info,
                payload,
            } => {
                if self.av2.other_layer(frame_info.layer_id.as_deref()) {
                    return Ok(());
                }
                if self.av2.configured() {
                    require_codec(VideoCodecCommon::AV2, frame_info.codec_id)?;
                    require_codec(frame_info.codec_id, payload.codec_id())?;
                    let VideoFrameUnit::Av2 { unit } = payload else {
                        unreachable!()
                    };
                    let prepared = self
                        .av2
                        .prepare(unit, frame_info, self.video_cfg.as_ref())?;
                    return self.write_av2_sample(frame_info, prepared);
                }
                if let Some(cfg) = &self.video_cfg {
                    if cfg.selected_layer != frame_info.layer_id {
                        return Ok(());
                    }
                    require_codec(cfg.codec, frame_info.codec_id)?;
                } else {
                    self.check_pending_video(frame_info.codec_id, frame_info.layer_id.as_deref())?;
                }
                let payload = encode_video_sample_payload(frame_info.codec_id, payload)?;
                if self.video_cfg.is_some() {
                    self.write_configured_video_sample(frame_info, &payload)?;
                } else {
                    self.reserve_pending(self.pending_video.len(), 128, payload.len())?;
                    self.pending_video.push_back((frame_info.clone(), payload));
                }
            }
            MediaFrame::Audio {
                frame_info,
                payload,
            } => {
                if let Some(cfg) = &self.audio_cfg {
                    require_codec(cfg.codec, frame_info.codec_id)?;
                    self.write_audio_sample(frame_info, payload)?;
                } else {
                    if !supports_audio_codec(frame_info.codec_id) {
                        return Err(Mp4AdapterError::UnsupportedCodec(format!(
                            "unsupported MP4 audio codec {:?}",
                            frame_info.codec_id
                        )));
                    }
                    if let Some((first, _)) = self.pending_audio.front() {
                        require_codec(first.codec_id, frame_info.codec_id)?;
                    }
                    self.reserve_pending(self.pending_audio.len(), 256, payload.len())?;
                    self.pending_audio
                        .push_back((frame_info.clone(), payload.clone()));
                }
            }
            MediaFrame::Metadata { .. } => {}
        }
        Ok(())
    }

    /// Finalize the `mdat` header size and write trailing `moov` box.
    pub fn finish(mut self) -> Mp4AdapterResult<Mp4MuxStats> {
        self.video_mode.check(false)?;
        if let VideoMode::File(track) = &self.video_mode {
            if self.pair_layout.is_some() {
                return Err(Mp4AdapterError::UnsupportedCodec(
                    "AV2 file copy requires one standalone video track".into(),
                ));
            }
            track.check_finish()?;
        }
        let media_span = if let VideoMode::Paired(track) = &mut self.video_mode {
            let (span, delta) = track.validator.finish_timing(self.video_presentation)?;
            for samples in [&mut self.video_samples, &mut track.samples] {
                let last = samples
                    .last_mut()
                    .ok_or(Mp4AdapterError::NoSupportedTracks)?;
                last.intrinsic_duration_ticks = Some(delta);
            }
            Some(span)
        } else {
            self.video_presentation.and_then(|p| p.media_span)
        };
        if !self.pending_video.is_empty() {
            return Err(Mp4AdapterError::MissingTrackConfiguration { kind: "video" });
        }
        if !self.pending_audio.is_empty() {
            return Err(Mp4AdapterError::MissingTrackConfiguration { kind: "audio" });
        }
        self.av2_clock.finish()?;
        self.av2.check_file_samples()?;
        if self.video_samples.is_empty() && self.audio_samples.is_empty() {
            return Err(Mp4AdapterError::NoSupportedTracks);
        }
        self.ensure_file_header()?;

        // Audio may have opened mdat before the video track was known. Keep
        // the ftyp extent fixed so every previously written offset survives.
        if self
            .video_cfg
            .as_ref()
            .is_some_and(|v| v.codec == VideoCodecCommon::AV2)
        {
            let ftyp = Self::file_type(FourCC::AV02)?;
            debug_assert_eq!(ftyp.len() as u64, self.mdat_box_offset);
            self.writer.seek(SeekFrom::Start(0))?;
            self.writer.write_all(&ftyp)?;
        }

        // Patch 64-bit `mdat` largesize at offset `mdat_box_offset + 8`.
        let total_mdat_size = 16u64 + self.mdat_payload_bytes;
        self.writer
            .seek(SeekFrom::Start(self.mdat_box_offset + 8))?;
        self.writer.write_all(&total_mdat_size.to_be_bytes())?;
        self.writer.seek(SeekFrom::End(0))?;

        let mut video_plan = if self.video_cfg.is_some() && !self.video_samples.is_empty() {
            let timescale = NonZeroU32::new(VIDEO_TIMESCALE).expect("video media clock");
            Some(prepare_track_timing(
                &self.video_samples,
                self.video_first_dts_ns.unwrap_or(0),
                self.video_cadence.step_ticks(VIDEO_TIMESCALE),
                timescale,
                media_span,
            )?)
        } else {
            None
        };
        let mut audio_plan = if let Some(acfg) = &self.audio_cfg
            && !self.audio_samples.is_empty()
        {
            Some(prepare_track_timing(
                &self.audio_samples,
                self.audio_first_dts_ns.unwrap_or(0),
                acfg.default_sample_ticks.max(1),
                acfg.timescale,
                None,
            )?)
        } else {
            None
        };

        if let (Some(plan), Some(edit)) = (&mut audio_plan, self.audio_presentation) {
            // Keep stts and mdhd on the decode clock. The edit advances only
            // the first audible PTS and can end partway through the final AU.
            let available = plan
                .timings
                .total_duration
                .checked_sub(edit.media_time as u64)
                .filter(|&remaining| remaining > 0)
                .ok_or_else(|| {
                    Mp4AdapterError::InvalidSampleTable("recording ended in audio priming".into())
                })?;
            plan.first_pts_ns += edit.skip_ns;
            plan.media_time = edit.media_time;
            plan.span_ticks =
                u128::from(edit.duration.map_or(available, |d| d.get().min(available)));
        }
        let movie_scale = if let Some(edit) = self.video_presentation {
            let plan = video_plan.as_mut().ok_or_else(|| {
                Mp4AdapterError::InvalidSampleTable("video edit requires video samples".into())
            })?;
            edit.apply(plan)?;
            let audio = audio_plan
                .as_ref()
                .map(|audio| {
                    let delta = u64::try_from(audio.first_pts_ns.abs_diff(plan.first_pts_ns))
                        .map_err(|_| {
                            Mp4AdapterError::InvalidSampleTable("track delay overflow".into())
                        })?;
                    Ok::<_, Mp4AdapterError>((audio.timescale, delta))
                })
                .transpose()?;
            edit.movie_timescale(audio)?
        } else {
            // An audio track can start a fraction of a millisecond after
            // the video. Keep the edit delay on its native sample clock.
            audio_plan.as_ref().map_or_else(
                || NonZeroU32::new(MOVIE_TIMESCALE).unwrap(),
                |plan| plan.timescale,
            )
        };
        let movie_first_pts_ns = [
            video_plan.as_ref().map(|p| p.first_pts_ns),
            audio_plan.as_ref().map(|p| p.first_pts_ns),
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(0);

        let mut tracks = Vec::new();
        let mut next_track_id = 1u32;
        let mut max_movie_duration: u64 = 0;

        if let Some(plan) = video_plan {
            let timescale = plan.timescale;
            let (tkhd_duration, edts) = track_presentation(
                &plan,
                movie_first_pts_ns,
                movie_scale,
                self.video_presentation
                    .map_or(TrackEdit::None, TrackEdit::Video),
            )?;
            let media_duration_ticks = plan.media_end;
            max_movie_duration = max_movie_duration.max(tkhd_duration);

            let mut tkhd = TrackHeaderBox::default_video(
                next_track_id,
                self.video_dimensions.0.min(u32::from(u16::MAX)) as u16,
                self.video_dimensions.1.min(u32::from(u16::MAX)) as u16,
                tkhd_duration,
            );
            if let (VideoMode::Paired(_), Some(layout)) = (&self.video_mode, self.pair_layout) {
                layout.apply(&mut tkhd);
            }
            if tkhd.duration > u64::from(u32::MAX) {
                tkhd.full_header.version = 1;
            }
            let mdhd = MediaHeaderBox {
                full_header: FullBoxHeader::new(
                    u8::from(media_duration_ticks > u64::from(u32::MAX)),
                    0,
                ),
                creation_time: 0,
                modification_time: 0,
                timescale,
                duration: media_duration_ticks,
                language: *b"und",
            };
            let timing = VideoTiming::new(tkhd, mdhd, edts, plan.timings)?;
            let (visual, auxiliary) = match self.video_mode {
                VideoMode::Paired(track) => {
                    // Apply the validated common interval to both decode orders.
                    let invalid = || {
                        Mp4AdapterError::InvalidSampleTable(
                            "AV2 colour and alpha composition intervals differ".into(),
                        )
                    };
                    let alpha_plan = prepare_track_timing(
                        &track.samples,
                        self.video_first_dts_ns.unwrap_or(0),
                        self.video_cadence.step_ticks(VIDEO_TIMESCALE),
                        timescale,
                        media_span,
                    )?;
                    if alpha_plan.media_end != media_duration_ticks {
                        return Err(invalid());
                    }
                    let mut alpha = VideoTiming::new(
                        timing.tkhd.clone(),
                        timing.mdhd.clone(),
                        timing.edts.clone(),
                        alpha_plan.timings,
                    )?;
                    let colour_id = next_track_id;
                    next_track_id += 1;
                    alpha.tkhd.track_id = next_track_id;
                    let (colour_groups, mask_groups) = track.validator.into_visual();
                    (
                        colour_groups,
                        Some(alpha.track(
                            &track.samples,
                            track.entries,
                            Some(colour_id),
                            mask_groups,
                        )?),
                    )
                }
                VideoMode::File(track) => (track.visual, None),
                VideoMode::Standard => (Default::default(), None),
                VideoMode::WriteFailed => unreachable!("checked file state"),
            };
            tracks.push(timing.track(&self.video_samples, self.video_entries, None, visual)?);
            tracks.extend(auxiliary);
            next_track_id += 1;
        }

        if let (Some(acfg), Some(plan)) = (&self.audio_cfg, audio_plan) {
            let (tkhd_duration, edts) = track_presentation(
                &plan,
                movie_first_pts_ns,
                movie_scale,
                self.audio_presentation
                    .map_or(TrackEdit::None, |_| TrackEdit::Audio),
            )?;
            let SampleTimings {
                durations,
                total_duration: media_duration_ticks,
                ..
            } = plan.timings;
            max_movie_duration = max_movie_duration.max(tkhd_duration);

            let sizes: Vec<u32> = self.audio_samples.iter().map(|s| s.size).collect();
            let offsets: Vec<u64> = self.audio_samples.iter().map(|s| s.file_offset).collect();
            let mut tkhd = TrackHeaderBox::default_audio(next_track_id, tkhd_duration);
            if tkhd.duration > u64::from(u32::MAX) {
                tkhd.full_header.version = 1;
            }
            let mdhd = MediaHeaderBox {
                full_header: FullBoxHeader::new(
                    u8::from(media_duration_ticks > u64::from(u32::MAX)),
                    0,
                ),
                creation_time: 0,
                modification_time: 0,
                timescale: acfg.timescale,
                duration: media_duration_ticks,
                language: *b"und",
            };
            tracks.push(TrackBox {
                tkhd,
                tref: None,
                trgr: None,
                edts,
                mdia: MediaBox {
                    mdhd,
                    hdlr: HandlerBox::audio("SoundHandler"),
                    minf: MediaInformationBox {
                        media_header: None,
                        dinf: None,
                        stbl: SampleTableBox {
                            stsd: SampleDescriptionBox {
                                full_header: FullBoxHeader::new(0, 0),
                                entries: self.audio_entries.clone(),
                            },
                            stts: rle_stts(&durations)?,
                            ctts: None,
                            stsc: rle_stsc(&self.audio_samples),
                            stsz: SampleSizeBox {
                                full_header: FullBoxHeader::new(0, 0),
                                mode: SampleSizeMode::Variable(sizes),
                            },
                            stco: ChunkOffsetBox {
                                full_header: FullBoxHeader::new(0, 0),
                                offsets,
                            },
                            stss: sync_sample_box(&self.audio_samples)?,
                            sdtp: None,
                            sbgp: Vec::new(),
                            sgpd: Vec::new(),
                            saiz: Vec::new(),
                            saio: Vec::new(),
                            senc: None,
                        },
                    },
                },
                udta: None,
                meta: None,
            });
            next_track_id += 1;
        }

        let mvhd = MovieHeaderBox {
            full_header: FullBoxHeader::new(u8::from(max_movie_duration > u64::from(u32::MAX)), 0),
            timescale: movie_scale,
            duration: max_movie_duration,
            next_track_id,
            ..MovieHeaderBox::default()
        };
        let moov = MovieBox {
            mvhd,
            tracks,
            mvex: None,
            udta: None,
            meta: None,
            pssh: Vec::new(),
        };
        let moov_bytes = encode_box(FourCC::MOOV, &moov)?;
        self.writer.write_all(&moov_bytes)?;
        self.writer.flush()?;
        self.bytes_written += moov_bytes.len() as u64;

        Ok(Mp4MuxStats {
            video_frames: self.video_samples.len() as u64,
            audio_frames: self.audio_samples.len() as u64,
            bytes_written: self.bytes_written,
            fragments_written: 0,
        })
    }
}
