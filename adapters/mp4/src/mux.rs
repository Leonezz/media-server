use std::{
    collections::VecDeque,
    io::{Seek, SeekFrom, Write},
    num::NonZeroU32,
};

use bytes::{Bytes, BytesMut};
use codec_common::{FrameType, video::VideoFrameUnit};
use media_core::MediaFrame;
use mp4_formats::{
    boxes::{
        ChunkOffsetBox, CompositionOffsetBox, CttsEntries, CttsEntryV0, CttsEntryV1, EditBox,
        EditListBox, EditListEntry, FileTypeBox, HandlerBox, MediaBox, MediaHeaderBox,
        MediaInformationBox, MovieBox, MovieExtendsBox, MovieExtendsHeaderBox, MovieFragmentBox,
        MovieFragmentHeaderBox, MovieHeaderBox, SampleDescriptionBox, SampleEntry, SampleFlags,
        SampleSizeBox, SampleSizeMode, SampleTableBox, SampleToChunkBox, StscEntry, SttsEntry,
        SyncSampleBox, TfhdFlags, TimeToSampleBox, TrackBox, TrackExtendsBox, TrackFragmentBox,
        TrackFragmentDecodeTimeBox, TrackFragmentHeaderBox, TrackHeaderBox, TrackRunBox,
        TrunSample,
    },
    fourcc::FourCC,
    header::{BoxHeader, FullBoxHeader, encode_box},
};
use wire_codec::{ByteWriter, NaluPackaging, WireEncode, WireEncodeWith};

use crate::{
    errors::{Mp4AdapterError, Mp4AdapterResult},
    track::{audio_default_sample_ticks, encode_audio_sample_entry, encode_video_sample_entry},
};

pub(crate) const MOVIE_TIMESCALE: u32 = 1_000;
pub(crate) const VIDEO_TIMESCALE: u32 = 90_000;
pub(crate) const DEFAULT_VIDEO_STEP_TICKS: u32 = 3_000; // ~30 fps at 90 kHz
pub(crate) const DEFAULT_VIDEO_STEP_NS: u64 = 33_333_333; // ~30 fps in nanoseconds
pub(crate) const MAX_STEADY_SAMPLE_STEP_NS: u64 = 10_000_000_000; // 10s sanity ceiling (>= 0.1 fps)
pub(crate) const DEFAULT_FRAGMENT_DURATION_NS: u64 = 2_000_000_000; // 2s
pub(crate) const DEFAULT_MAX_FRAGMENT_DURATION_NS: u64 = 10_000_000_000; // 10s ceiling
pub(crate) const DEFAULT_MAX_FRAGMENT_BYTES: usize = 32 * 1024 * 1024; // 32 MiB ceiling

/// Summary counters produced by [`Mp4Muxer`] or [`Fmp4Muxer`] upon finishing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mp4MuxStats {
    pub video_frames: u64,
    pub audio_frames: u64,
    pub bytes_written: u64,
    pub fragments_written: u64,
}

#[inline]
fn rescale_ns_to_ticks(ns: u64, timescale: u32) -> u64 {
    let scaled = ((u128::from(ns) * u128::from(timescale)) + 500_000_000) / 1_000_000_000;
    u64::try_from(scaled).unwrap_or(u64::MAX)
}

#[inline]
pub(crate) fn rescale_ticks_to_ns(ticks: u64, timescale: u32) -> u64 {
    let ts = u128::from(timescale.max(1));
    let scaled = (u128::from(ticks) * 1_000_000_000u128 + (ts / 2)) / ts;
    u64::try_from(scaled).unwrap_or(u64::MAX)
}

#[inline]
pub(crate) fn max_steady_sample_step_ticks(timescale: u32) -> u64 {
    rescale_ns_to_ticks(MAX_STEADY_SAMPLE_STEP_NS, timescale).max(1)
}

/// Tracks steady inter-sample cadence (including low-frame-rate streams such as 1 fps) while
/// rejecting isolated stream pauses / timestamp jumps from polluting trailing/EOS sample durations.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct CadenceTracker {
    last_dts: Option<u64>,
    established_step: Option<u64>,
    pending_slow_delta: Option<u64>,
}

impl CadenceTracker {
    fn next_state(&self, delta: u64, max_steady_step: u64) -> (Option<u64>, Option<u64>) {
        if delta == 0 || delta > max_steady_step {
            return (self.established_step, None);
        }
        match self.established_step {
            None => (Some(delta), None),
            Some(cur) => {
                if delta <= cur.saturating_mul(2) {
                    (Some(delta), None)
                } else {
                    if let Some(prev_slow) = self.pending_slow_delta {
                        let (lo, hi) = if prev_slow <= delta {
                            (prev_slow, delta)
                        } else {
                            (delta, prev_slow)
                        };
                        if hi.saturating_mul(4) <= lo.saturating_mul(5) {
                            return (Some(delta), None);
                        }
                    }
                    (Some(cur), Some(delta))
                }
            }
        }
    }

    #[inline]
    pub(crate) fn peek_step_at(&self, dts: u64, max_steady_step: u64, default_step: u64) -> u64 {
        if let Some(prev) = self.last_dts
            && dts > prev
        {
            let (est, _) = self.next_state(dts - prev, max_steady_step);
            est.unwrap_or(default_step).max(1)
        } else {
            self.established_step.unwrap_or(default_step).max(1)
        }
    }

    #[inline]
    pub(crate) fn observe_dts(&mut self, dts: u64, max_steady_step: u64) {
        if let Some(prev) = self.last_dts {
            if dts > prev {
                let (est, pending) = self.next_state(dts - prev, max_steady_step);
                self.established_step = est;
                self.pending_slow_delta = pending;
                self.last_dts = Some(dts);
            }
        } else {
            self.last_dts = Some(dts);
        }
    }

    #[inline]
    pub(crate) fn step_or(&self, default_step: u64) -> u64 {
        self.established_step.unwrap_or(default_step).max(1)
    }
}

#[inline]
fn rescale_signed_ns_to_ticks(delta_ns: i128, timescale: u32) -> i64 {
    let num = delta_ns * i128::from(timescale);
    let scaled = if num >= 0 {
        (num + 500_000_000) / 1_000_000_000
    } else {
        (num - 500_000_000) / 1_000_000_000
    };
    i64::try_from(scaled).unwrap_or(if scaled >= 0 { i64::MAX } else { i64::MIN })
}

pub(crate) fn encode_video_sample_payload(payload: &VideoFrameUnit) -> Mp4AdapterResult<Bytes> {
    // Emitted `avcC`/`hvcC` records are always normalized to 4-byte NALU length prefixes.
    let packaging = NaluPackaging::LengthPrefixed { len_bytes: 4 };
    let mut buf = BytesMut::new();
    {
        let mut writer = ByteWriter::new(&mut buf);
        payload.encode_with(&mut writer, packaging)?;
    }
    Ok(buf.freeze())
}

pub(crate) fn build_mux_audio_config(
    config: &codec_common::audio::AudioConfig,
) -> Mp4AdapterResult<MuxAudioConfig> {
    let (entry, timescale) = encode_audio_sample_entry(0, config)?;
    let (default_sample_ticks, is_opus) = audio_default_sample_ticks(config);
    Ok(MuxAudioConfig {
        entry,
        timescale,
        default_sample_ticks,
        is_opus,
    })
}

#[inline]
pub(crate) fn audio_sample_intrinsic_ticks(cfg: &MuxAudioConfig, payload: &[u8]) -> Option<u32> {
    if cfg.is_opus {
        codec_opus::packet::OpusPacketSummary::inspect(payload)
            .ok()
            .map(|s| s.total_samples_48k())
            .or(Some(cfg.default_sample_ticks))
    } else {
        Some(cfg.default_sample_ticks)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct MuxVideoConfig {
    pub(crate) entry: SampleEntry,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) selected_layer: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct MuxAudioConfig {
    pub(crate) entry: SampleEntry,
    pub(crate) timescale: u32,
    pub(crate) default_sample_ticks: u32,
    pub(crate) is_opus: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct BufferedSample {
    pub(crate) dts_ns: u64,
    pub(crate) pts_ns: u64,
    pub(crate) is_sync: bool,
    pub(crate) intrinsic_duration_ticks: Option<u32>,
    pub(crate) payload: Bytes,
}

#[derive(Debug, Clone)]
struct StdSampleRecord {
    file_offset: u64,
    size: u32,
    dts_ticks: u64,
    pts_ticks: i64,
    is_sync: bool,
    intrinsic_duration_ticks: Option<u32>,
    sample_description_index: NonZeroU32,
}

struct SampleTimings {
    durations: Vec<u32>,
    ctts: Option<(bool, Vec<i64>)>,
    total_duration: u64,
}

/// Computes per-sample `duration_ticks`, optional signed `cts_ticks`, and total duration in ticks
/// from a monotonic list of `(dts_ticks, pts_ticks, intrinsic_duration_ticks)`.
///
/// Steady cadences (including low-frame-rate streams like 1 fps) update `cadence`, whereas an
/// isolated stream pause (> 2x established cadence) preserves the prior continuous step for
/// trailing/EOS samples without intrinsic durations.
fn compute_sample_timings(
    samples: &[(u64, i64, Option<u32>)],
    default_step_ticks: u32,
    max_steady_step_ticks: u64,
    cadence: &mut CadenceTracker,
    next_dts_ticks: Option<u64>,
) -> SampleTimings {
    if samples.is_empty() {
        return SampleTimings {
            durations: Vec::new(),
            ctts: None,
            total_duration: 0,
        };
    }

    for &(dts, _, _) in samples {
        cadence.observe_dts(dts, max_steady_step_ticks);
    }
    let fallback_dur =
        u32::try_from(cadence.step_or(u64::from(default_step_ticks.max(1)))).unwrap_or(u32::MAX);

    let mut durations = Vec::with_capacity(samples.len());
    for idx in 0..samples.len() {
        let dur = if idx + 1 < samples.len() {
            let delta = samples[idx + 1].0.saturating_sub(samples[idx].0);
            u32::try_from(delta).unwrap_or(u32::MAX)
        } else if let Some(next_dts) = next_dts_ticks {
            let delta = next_dts.saturating_sub(samples[idx].0);
            u32::try_from(delta).unwrap_or(u32::MAX)
        } else if let Some(intrinsic) = samples[idx].2 {
            intrinsic.max(1)
        } else {
            fallback_dur
        };
        durations.push(dur);
    }

    let total_duration: u64 = durations.iter().map(|&d| u64::from(d)).sum();
    let mut cts_offsets = Vec::with_capacity(samples.len());
    let mut any_nonzero_cts = false;
    let mut any_negative_cts = false;
    for &(dts, pts, _) in samples {
        let cts = i128::from(pts) - i128::from(dts);
        let cts64 = i64::try_from(cts).unwrap_or(0);
        if cts64 != 0 {
            any_nonzero_cts = true;
        }
        if cts64 < 0 {
            any_negative_cts = true;
        }
        cts_offsets.push(cts64);
    }

    let ctts = any_nonzero_cts.then_some((any_negative_cts, cts_offsets));
    SampleTimings {
        durations,
        ctts,
        total_duration,
    }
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

fn rle_stts(durations: &[u32]) -> TimeToSampleBox {
    let mut entries: Vec<SttsEntry> = Vec::new();
    for &dur in durations {
        if let Some(last) = entries.last_mut()
            && last.sample_delta == dur
        {
            last.sample_count = last.sample_count.saturating_add(1);
            continue;
        }
        entries.push(SttsEntry {
            sample_count: 1,
            sample_delta: dur,
        });
    }
    TimeToSampleBox {
        full_header: FullBoxHeader::new(0, 0),
        entries,
    }
}

fn rle_ctts(negative: bool, offsets: &[i64]) -> CompositionOffsetBox {
    if negative {
        let mut entries: Vec<CttsEntryV1> = Vec::new();
        for &off in offsets {
            let val = i32::try_from(off).unwrap_or(0);
            if let Some(last) = entries.last_mut()
                && last.sample_offset == val
            {
                last.sample_count = last.sample_count.saturating_add(1);
                continue;
            }
            entries.push(CttsEntryV1 {
                sample_count: 1,
                sample_offset: val,
            });
        }
        CompositionOffsetBox {
            full_header: FullBoxHeader::new(1, 0),
            entries: CttsEntries::V1(entries),
        }
    } else {
        let mut entries: Vec<CttsEntryV0> = Vec::new();
        for &off in offsets {
            let val = u32::try_from(off).unwrap_or(0);
            if let Some(last) = entries.last_mut()
                && last.sample_offset == val
            {
                last.sample_count = last.sample_count.saturating_add(1);
                continue;
            }
            entries.push(CttsEntryV0 {
                sample_count: 1,
                sample_offset: val,
            });
        }
        CompositionOffsetBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: CttsEntries::V0(entries),
        }
    }
}

fn build_edit_box(
    start_delay_movie_ticks: u64,
    media_duration_movie_ticks: u64,
) -> Option<EditBox> {
    if start_delay_movie_ticks == 0 {
        return None;
    }
    let use_v1 = start_delay_movie_ticks > u64::from(u32::MAX)
        || media_duration_movie_ticks > u64::from(u32::MAX);
    Some(EditBox {
        elst: EditListBox {
            full_header: FullBoxHeader::new(u8::from(use_v1), 0),
            entries: vec![
                EditListEntry {
                    segment_duration: start_delay_movie_ticks,
                    media_time: -1,
                    media_rate_integer: 1,
                    media_rate_fraction: 0,
                },
                EditListEntry {
                    segment_duration: media_duration_movie_ticks,
                    media_time: 0,
                    media_rate_integer: 1,
                    media_rate_fraction: 0,
                },
            ],
        },
    })
}

pub(crate) fn empty_sample_table(entry: SampleEntry) -> SampleTableBox {
    SampleTableBox {
        stsd: SampleDescriptionBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: vec![entry],
        },
        stts: TimeToSampleBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: Vec::new(),
        },
        ctts: None,
        stsc: SampleToChunkBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: Vec::new(),
        },
        stsz: SampleSizeBox {
            full_header: FullBoxHeader::new(0, 0),
            mode: SampleSizeMode::Variable(Vec::new()),
        },
        stco: ChunkOffsetBox {
            full_header: FullBoxHeader::new(0, 0),
            offsets: Vec::new(),
        },
        stss: None,
        sdtp: None,
        sbgp: Vec::new(),
        sgpd: Vec::new(),
    }
}

pub(crate) fn write_mdat_header_64<W: Write>(
    writer: &mut W,
    total_box_size: u64,
) -> Mp4AdapterResult<()> {
    let mut header = [0u8; 16];
    header[0..4].copy_from_slice(&1u32.to_be_bytes());
    header[4..8].copy_from_slice(FourCC::MDAT.as_bytes());
    header[8..16].copy_from_slice(&total_box_size.to_be_bytes());
    writer.write_all(&header)?;
    Ok(())
}

pub(crate) struct PreparedTraf {
    pub(crate) traf: TrackFragmentBox,
    pub(crate) payload_len: usize,
}

pub(crate) fn build_fmp4_init_segment(
    video_cfg: Option<&MuxVideoConfig>,
    audio_cfg: Option<&MuxAudioConfig>,
    include_video: bool,
    include_audio: bool,
) -> Mp4AdapterResult<(Bytes, Option<u32>, Option<u32>)> {
    build_fragmented_init_segment(
        video_cfg,
        audio_cfg,
        include_video,
        include_audio,
        &[FourCC::ISO5, FourCC::ISO6, FourCC::MP41],
    )
}

pub(crate) fn build_cmaf_init_segment(
    video_cfg: Option<&MuxVideoConfig>,
    audio_cfg: Option<&MuxAudioConfig>,
    include_video: bool,
    include_audio: bool,
) -> Mp4AdapterResult<(Bytes, Option<u32>, Option<u32>)> {
    build_fragmented_init_segment(
        video_cfg,
        audio_cfg,
        include_video,
        include_audio,
        &[FourCC::ISO5, FourCC::ISO6, FourCC::CMFC, FourCC::MP41],
    )
}

pub fn encode_styp_box() -> Mp4AdapterResult<Bytes> {
    let styp = mp4_formats::boxes::SegmentTypeBox {
        major_brand: FourCC::MSDH,
        minor_version: 0,
        compatible_brands: vec![FourCC::MSDH, FourCC::MSIX, FourCC::CMFC],
    };
    Ok(encode_box(FourCC::STYP, &styp)?)
}

fn build_fragmented_init_segment(
    video_cfg: Option<&MuxVideoConfig>,
    audio_cfg: Option<&MuxAudioConfig>,
    include_video: bool,
    include_audio: bool,
    compatible_brands: &[FourCC],
) -> Mp4AdapterResult<(Bytes, Option<u32>, Option<u32>)> {
    let mut tracks = Vec::new();
    let mut trexs = Vec::new();
    let mut next_track_id = 1u32;
    let mut video_track_id = None;
    let mut audio_track_id = None;

    if include_video && let Some(vcfg) = video_cfg {
        let tid = next_track_id;
        next_track_id += 1;
        video_track_id = Some(tid);
        tracks.push(TrackBox {
            tkhd: TrackHeaderBox::default_video(
                tid,
                vcfg.width.min(u32::from(u16::MAX)) as u16,
                vcfg.height.min(u32::from(u16::MAX)) as u16,
                0,
            ),
            tref: None,
            edts: None,
            mdia: MediaBox {
                mdhd: MediaHeaderBox {
                    full_header: FullBoxHeader::new(0, 0),
                    timescale: NonZeroU32::new(VIDEO_TIMESCALE).expect("non-zero"),
                    duration: 0,
                    ..MediaHeaderBox::default()
                },
                hdlr: HandlerBox::video("VideoHandler"),
                minf: MediaInformationBox {
                    media_header: None,
                    dinf: None,
                    stbl: empty_sample_table(vcfg.entry.clone()),
                },
            },
            udta: None,
            meta: None,
        });
        trexs.push(TrackExtendsBox {
            full_header: FullBoxHeader::new(0, 0),
            track_id: tid,
            default_sample_description_index: 1,
            default_sample_duration: DEFAULT_VIDEO_STEP_TICKS,
            default_sample_size: 0,
            default_sample_flags: SampleFlags::non_sync(),
        });
    }

    if include_audio && let Some(acfg) = audio_cfg {
        let tid = next_track_id;
        next_track_id += 1;
        audio_track_id = Some(tid);
        tracks.push(TrackBox {
            tkhd: TrackHeaderBox::default_audio(tid, 0),
            tref: None,
            edts: None,
            mdia: MediaBox {
                mdhd: MediaHeaderBox {
                    full_header: FullBoxHeader::new(0, 0),
                    timescale: NonZeroU32::new(acfg.timescale.max(1)).expect("non-zero"),
                    duration: 0,
                    ..MediaHeaderBox::default()
                },
                hdlr: HandlerBox::audio("SoundHandler"),
                minf: MediaInformationBox {
                    media_header: None,
                    dinf: None,
                    stbl: empty_sample_table(acfg.entry.clone()),
                },
            },
            udta: None,
            meta: None,
        });
        trexs.push(TrackExtendsBox {
            full_header: FullBoxHeader::new(0, 0),
            track_id: tid,
            default_sample_description_index: 1,
            default_sample_duration: acfg.default_sample_ticks.max(1),
            default_sample_size: 0,
            default_sample_flags: SampleFlags::keyframe(),
        });
    }

    if tracks.is_empty() {
        return Err(Mp4AdapterError::NoSupportedTracks);
    }

    let ftyp = FileTypeBox {
        major_brand: FourCC::ISO5,
        minor_version: 0x200,
        compatible_brands: compatible_brands.to_vec(),
    };
    let ftyp_bytes = encode_box(FourCC::FTYP, &ftyp)?;

    let moov = MovieBox {
        mvhd: MovieHeaderBox {
            timescale: NonZeroU32::new(MOVIE_TIMESCALE).expect("non-zero"),
            duration: 0,
            next_track_id,
            ..MovieHeaderBox::default()
        },
        tracks,
        mvex: Some(MovieExtendsBox {
            mehd: Some(MovieExtendsHeaderBox {
                full_header: FullBoxHeader::new(0, 0),
                fragment_duration: 0,
            }),
            trexs,
            leva: None,
            treps: Vec::new(),
        }),
        udta: None,
        meta: None,
        pssh: Vec::new(),
    };
    let moov_bytes = encode_box(FourCC::MOOV, &moov)?;

    let mut init_buf = BytesMut::with_capacity(ftyp_bytes.len() + moov_bytes.len());
    init_buf.extend_from_slice(&ftyp_bytes);
    init_buf.extend_from_slice(&moov_bytes);
    Ok((init_buf.freeze(), video_track_id, audio_track_id))
}

pub(crate) fn encode_fmp4_fragment(
    sequence_number: u32,
    mut prepared: Vec<PreparedTraf>,
    mdat_payload: &[u8],
) -> Mp4AdapterResult<Bytes> {
    let dummy_moof = MovieFragmentBox {
        mfhd: MovieFragmentHeaderBox {
            full_header: FullBoxHeader::new(0, 0),
            sequence_number,
        },
        pssh: Vec::new(),
        trafs: prepared.iter().map(|p| p.traf.clone()).collect(),
    };
    let dummy_bytes = encode_box(FourCC::MOOF, &dummy_moof)?;
    let moof_len = dummy_bytes.len();
    let mdat_header_size = if mdat_payload.len() + 8 > u32::MAX as usize {
        16usize
    } else {
        8usize
    };

    let mut running_offset = moof_len + mdat_header_size;
    for entry in &mut prepared {
        let off = i32::try_from(running_offset).map_err(|_| {
            Mp4AdapterError::InvalidFragment("fMP4 fragment moof+offset exceeds i32".to_owned())
        })?;
        entry.traf.truns[0].data_offset = Some(off);
        running_offset += entry.payload_len;
    }

    let final_moof = MovieFragmentBox {
        mfhd: MovieFragmentHeaderBox {
            full_header: FullBoxHeader::new(0, 0),
            sequence_number,
        },
        pssh: Vec::new(),
        trafs: prepared.into_iter().map(|p| p.traf).collect(),
    };
    let moof_bytes = encode_box(FourCC::MOOF, &final_moof)?;
    if moof_bytes.len() != moof_len {
        return Err(Mp4AdapterError::InvalidFragment(format!(
            "fMP4 moof encoded size mismatch: {} != {}",
            moof_bytes.len(),
            moof_len
        )));
    }

    let mut out = BytesMut::with_capacity(moof_bytes.len() + mdat_header_size + mdat_payload.len());
    out.extend_from_slice(&moof_bytes);
    if mdat_header_size == 16 {
        let mut hdr = [0u8; 16];
        hdr[0..4].copy_from_slice(&1u32.to_be_bytes());
        hdr[4..8].copy_from_slice(FourCC::MDAT.as_bytes());
        hdr[8..16].copy_from_slice(&((16 + mdat_payload.len()) as u64).to_be_bytes());
        out.extend_from_slice(&hdr);
    } else {
        let mut hdr_buf = BytesMut::with_capacity(8);
        BoxHeader {
            box_type: FourCC::MDAT,
            user_type: None,
            header_size: 8,
            payload_size: Some(mdat_payload.len() as u64),
        }
        .encode(&mut ByteWriter::new(&mut hdr_buf))?;
        out.extend_from_slice(&hdr_buf);
    }
    out.extend_from_slice(mdat_payload);
    Ok(out.freeze())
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
    video_entries: Vec<SampleEntry>,
    video_active_desc_index: NonZeroU32,
    audio_cfg: Option<MuxAudioConfig>,
    audio_entries: Vec<SampleEntry>,
    audio_active_desc_index: NonZeroU32,
    video_first_dts_ns: Option<u64>,
    audio_first_dts_ns: Option<u64>,
    video_last_dts_ticks: u64,
    audio_last_dts_ticks: u64,
    video_samples: Vec<StdSampleRecord>,
    audio_samples: Vec<StdSampleRecord>,
    pending_video: VecDeque<BufferedSample>,
    pending_audio: VecDeque<BufferedSample>,
    finished: bool,
}

impl<W: Write + Seek> Mp4Muxer<W> {
    pub fn new(writer: W) -> Self {
        let one = NonZeroU32::new(1).expect("non-zero");
        Self {
            writer,
            mdat_box_offset: 0,
            mdat_payload_bytes: 0,
            bytes_written: 0,
            header_written: false,
            video_cfg: None,
            video_entries: Vec::new(),
            video_active_desc_index: one,
            audio_cfg: None,
            audio_entries: Vec::new(),
            audio_active_desc_index: one,
            video_first_dts_ns: None,
            audio_first_dts_ns: None,
            video_last_dts_ticks: 0,
            audio_last_dts_ticks: 0,
            video_samples: Vec::new(),
            audio_samples: Vec::new(),
            pending_video: VecDeque::new(),
            pending_audio: VecDeque::new(),
            finished: false,
        }
    }

    fn ensure_file_header(&mut self) -> Mp4AdapterResult<()> {
        if self.header_written {
            return Ok(());
        }
        let ftyp = FileTypeBox {
            major_brand: FourCC::ISOM,
            minor_version: 0x200,
            compatible_brands: vec![FourCC::ISOM, FourCC::ISO2, FourCC::AVC1, FourCC::MP41],
        };
        let ftyp_bytes = encode_box(FourCC::FTYP, &ftyp)?;
        self.writer.write_all(&ftyp_bytes)?;
        self.mdat_box_offset = ftyp_bytes.len() as u64;
        write_mdat_header_64(&mut self.writer, 16)?;
        self.bytes_written = self.mdat_box_offset + 16;
        self.header_written = true;
        Ok(())
    }

    fn flush_pending_video(&mut self) -> Mp4AdapterResult<()> {
        if self.video_cfg.is_none() {
            return Ok(());
        }
        let mut drained = Vec::with_capacity(self.pending_video.len());
        while let Some(sample) = self.pending_video.pop_front() {
            drained.push(sample);
        }
        for sample in drained {
            self.write_video_sample(sample)?;
        }
        Ok(())
    }

    fn flush_pending_audio(&mut self) -> Mp4AdapterResult<()> {
        if self.audio_cfg.is_none() {
            return Ok(());
        }
        let mut drained = Vec::with_capacity(self.pending_audio.len());
        while let Some(sample) = self.pending_audio.pop_front() {
            drained.push(sample);
        }
        for sample in drained {
            self.write_audio_sample(sample)?;
        }
        Ok(())
    }

    fn write_video_sample(&mut self, sample: BufferedSample) -> Mp4AdapterResult<()> {
        self.ensure_file_header()?;
        let track_start_ns = *self.video_first_dts_ns.get_or_insert(sample.dts_ns);
        let rel_dts_ns = sample.dts_ns.saturating_sub(track_start_ns);
        let rel_pts_ns = i128::from(sample.pts_ns) - i128::from(track_start_ns);

        let mut dts_ticks = rescale_ns_to_ticks(rel_dts_ns, VIDEO_TIMESCALE);
        if dts_ticks < self.video_last_dts_ticks {
            dts_ticks = self.video_last_dts_ticks;
        }
        self.video_last_dts_ticks = dts_ticks;
        let pts_ticks = rescale_signed_ns_to_ticks(rel_pts_ns, VIDEO_TIMESCALE);

        let size = u32::try_from(sample.payload.len()).map_err(|_| {
            Mp4AdapterError::InvalidSampleTable("video sample exceeds 4 GiB".to_owned())
        })?;
        let file_offset = self.bytes_written;
        self.writer.write_all(&sample.payload)?;
        self.mdat_payload_bytes += u64::from(size);
        self.bytes_written += u64::from(size);
        self.video_samples.push(StdSampleRecord {
            file_offset,
            size,
            dts_ticks,
            pts_ticks,
            is_sync: sample.is_sync,
            intrinsic_duration_ticks: sample.intrinsic_duration_ticks,
            sample_description_index: self.video_active_desc_index,
        });
        Ok(())
    }

    fn write_audio_sample(&mut self, sample: BufferedSample) -> Mp4AdapterResult<()> {
        let (timescale, intrinsic_ticks) = {
            let acfg = self.audio_cfg.as_ref().ok_or_else(|| {
                Mp4AdapterError::InvalidSampleTable("missing audio config".to_owned())
            })?;
            let intrinsic = sample
                .intrinsic_duration_ticks
                .or_else(|| audio_sample_intrinsic_ticks(acfg, &sample.payload));
            (acfg.timescale, intrinsic)
        };
        self.ensure_file_header()?;
        let track_start_ns = *self.audio_first_dts_ns.get_or_insert(sample.dts_ns);
        let rel_dts_ns = sample.dts_ns.saturating_sub(track_start_ns);

        let mut dts_ticks = rescale_ns_to_ticks(rel_dts_ns, timescale);
        if dts_ticks < self.audio_last_dts_ticks {
            dts_ticks = self.audio_last_dts_ticks;
        }
        self.audio_last_dts_ticks = dts_ticks;

        let size = u32::try_from(sample.payload.len()).map_err(|_| {
            Mp4AdapterError::InvalidSampleTable("audio sample exceeds 4 GiB".to_owned())
        })?;
        let file_offset = self.bytes_written;
        self.writer.write_all(&sample.payload)?;
        self.mdat_payload_bytes += u64::from(size);
        self.bytes_written += u64::from(size);
        self.audio_samples.push(StdSampleRecord {
            file_offset,
            size,
            dts_ticks,
            pts_ticks: i64::try_from(dts_ticks).unwrap_or(i64::MAX),
            is_sync: true,
            intrinsic_duration_ticks: intrinsic_ticks,
            sample_description_index: self.audio_active_desc_index,
        });
        Ok(())
    }

    /// Push one [`MediaFrame`] into the muxer.
    pub fn write_frame(&mut self, frame: &MediaFrame) -> Mp4AdapterResult<()> {
        if self.finished {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "cannot write frames to finished Mp4Muxer".to_owned(),
            ));
        }
        match frame {
            MediaFrame::VideoConfig {
                config, layer_id, ..
            } => {
                if let Some(existing) = &self.video_cfg
                    && existing.selected_layer.as_deref() != layer_id.as_deref()
                {
                    return Ok(());
                }
                let (entry, width, height, _) = encode_video_sample_entry(config)?;
                if self.video_samples.is_empty() {
                    self.video_entries.clear();
                    self.video_entries.push(entry.clone());
                    self.video_active_desc_index = NonZeroU32::new(1).expect("non-zero");
                    self.video_cfg = Some(MuxVideoConfig {
                        entry,
                        width,
                        height,
                        selected_layer: layer_id.clone(),
                    });
                    self.flush_pending_video()?;
                } else if let Some(pos) = self.video_entries.iter().position(|e| *e == entry) {
                    self.video_active_desc_index =
                        NonZeroU32::new((pos + 1) as u32).expect("non-zero");
                } else {
                    self.video_entries.push(entry.clone());
                    self.video_active_desc_index =
                        NonZeroU32::new(self.video_entries.len() as u32).expect("non-zero");
                    if let Some(vcfg) = &mut self.video_cfg {
                        vcfg.entry = entry;
                        vcfg.width = vcfg.width.max(width);
                        vcfg.height = vcfg.height.max(height);
                    }
                }
            }
            MediaFrame::AudioConfig { config, .. } => {
                let acfg = build_mux_audio_config(config)?;
                if self.audio_samples.is_empty() {
                    self.audio_entries.clear();
                    self.audio_entries.push(acfg.entry.clone());
                    self.audio_active_desc_index = NonZeroU32::new(1).expect("non-zero");
                    self.audio_cfg = Some(acfg);
                    self.flush_pending_audio()?;
                } else {
                    if let Some(existing) = &self.audio_cfg
                        && existing.timescale != acfg.timescale
                    {
                        return Err(Mp4AdapterError::UnsupportedCodec(format!(
                            "incompatible mid-stream audio timescale change ({} -> {})",
                            existing.timescale, acfg.timescale
                        )));
                    }
                    if let Some(pos) = self.audio_entries.iter().position(|e| *e == acfg.entry) {
                        self.audio_active_desc_index =
                            NonZeroU32::new((pos + 1) as u32).expect("non-zero");
                    } else {
                        self.audio_entries.push(acfg.entry.clone());
                        self.audio_active_desc_index =
                            NonZeroU32::new(self.audio_entries.len() as u32).expect("non-zero");
                        self.audio_cfg = Some(acfg);
                    }
                }
            }
            MediaFrame::Video {
                frame_info,
                payload,
            } => {
                if let Some(cfg) = &self.video_cfg {
                    if cfg.selected_layer.as_deref() != frame_info.layer_id.as_deref() {
                        return Ok(());
                    }
                    let encoded = encode_video_sample_payload(payload)?;
                    self.write_video_sample(BufferedSample {
                        dts_ns: frame_info.timestamp.dts(),
                        pts_ns: frame_info.timestamp.pts(),
                        is_sync: frame_info.frame_type == FrameType::KeyFrame,
                        intrinsic_duration_ticks: None,
                        payload: encoded,
                    })?;
                } else {
                    let encoded = encode_video_sample_payload(payload)?;
                    if self.pending_video.len() < 128 {
                        self.pending_video.push_back(BufferedSample {
                            dts_ns: frame_info.timestamp.dts(),
                            pts_ns: frame_info.timestamp.pts(),
                            is_sync: frame_info.frame_type == FrameType::KeyFrame,
                            intrinsic_duration_ticks: None,
                            payload: encoded,
                        });
                    }
                }
            }
            MediaFrame::Audio {
                frame_info,
                payload,
            } => {
                let intrinsic = self
                    .audio_cfg
                    .as_ref()
                    .and_then(|cfg| audio_sample_intrinsic_ticks(cfg, payload));
                let sample = BufferedSample {
                    dts_ns: frame_info.timestamp_nano,
                    pts_ns: frame_info.timestamp_nano,
                    is_sync: true,
                    intrinsic_duration_ticks: intrinsic,
                    payload: payload.clone(),
                };
                if self.audio_cfg.is_some() {
                    self.write_audio_sample(sample)?;
                } else if self.pending_audio.len() < 256 {
                    self.pending_audio.push_back(sample);
                }
            }
            MediaFrame::Metadata { .. } => {}
        }
        Ok(())
    }

    /// Finalize the `mdat` header size and write trailing `moov` box.
    pub fn finish(mut self) -> Mp4AdapterResult<Mp4MuxStats> {
        self.finished = true;
        if self.video_samples.is_empty() && self.audio_samples.is_empty() {
            return Err(Mp4AdapterError::NoSupportedTracks);
        }
        self.ensure_file_header()?;

        // Patch 64-bit `mdat` largesize at offset `mdat_box_offset + 8`.
        let total_mdat_size = 16u64 + self.mdat_payload_bytes;
        self.writer
            .seek(SeekFrom::Start(self.mdat_box_offset + 8))?;
        self.writer.write_all(&total_mdat_size.to_be_bytes())?;
        self.writer.seek(SeekFrom::End(0))?;

        let base_dts_ns = match (self.video_first_dts_ns, self.audio_first_dts_ns) {
            (Some(v), Some(a)) => v.min(a),
            (Some(v), None) => v,
            (None, Some(a)) => a,
            (None, None) => 0,
        };
        let mut tracks = Vec::new();
        let mut next_track_id = 1u32;
        let mut max_movie_duration: u64 = 0;

        if let Some(vcfg) = &self.video_cfg
            && !self.video_samples.is_empty()
        {
            let sample_points: Vec<(u64, i64, Option<u32>)> = self
                .video_samples
                .iter()
                .map(|s| (s.dts_ticks, s.pts_ticks, s.intrinsic_duration_ticks))
                .collect();
            let mut video_cadence = CadenceTracker::default();
            let SampleTimings {
                durations,
                ctts: ctts_info,
                total_duration: media_duration_ticks,
            } = compute_sample_timings(
                &sample_points,
                DEFAULT_VIDEO_STEP_TICKS,
                max_steady_sample_step_ticks(VIDEO_TIMESCALE),
                &mut video_cadence,
                None,
            );
            let track_duration_movie = u64::try_from(
                (u128::from(media_duration_ticks) * u128::from(MOVIE_TIMESCALE))
                    / u128::from(VIDEO_TIMESCALE),
            )
            .unwrap_or(u64::MAX);
            let delay_ns = self
                .video_first_dts_ns
                .unwrap_or(base_dts_ns)
                .saturating_sub(base_dts_ns);
            let delay_movie_ticks = rescale_ns_to_ticks(delay_ns, MOVIE_TIMESCALE);
            let tkhd_duration = delay_movie_ticks.saturating_add(track_duration_movie);
            max_movie_duration = max_movie_duration.max(tkhd_duration);

            let sizes: Vec<u32> = self.video_samples.iter().map(|s| s.size).collect();
            let offsets: Vec<u64> = self.video_samples.iter().map(|s| s.file_offset).collect();
            let sync_numbers: Vec<NonZeroU32> = self
                .video_samples
                .iter()
                .enumerate()
                .filter_map(|(idx, s)| {
                    s.is_sync
                        .then(|| NonZeroU32::new((idx + 1) as u32))
                        .flatten()
                })
                .collect();
            let stss = (sync_numbers.len() != self.video_samples.len()).then_some(SyncSampleBox {
                full_header: FullBoxHeader::new(0, 0),
                sample_numbers: sync_numbers,
            });

            let mut tkhd = TrackHeaderBox::default_video(
                next_track_id,
                vcfg.width.min(u32::from(u16::MAX)) as u16,
                vcfg.height.min(u32::from(u16::MAX)) as u16,
                tkhd_duration,
            );
            tkhd.duration = tkhd_duration;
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
                timescale: NonZeroU32::new(VIDEO_TIMESCALE).expect("non-zero"),
                duration: media_duration_ticks,
                language: *b"und",
            };
            tracks.push(TrackBox {
                tkhd,
                tref: None,
                edts: build_edit_box(delay_movie_ticks, track_duration_movie),
                mdia: MediaBox {
                    mdhd,
                    hdlr: HandlerBox::video("VideoHandler"),
                    minf: MediaInformationBox {
                        media_header: None,
                        dinf: None,
                        stbl: SampleTableBox {
                            stsd: SampleDescriptionBox {
                                full_header: FullBoxHeader::new(0, 0),
                                entries: self.video_entries.clone(),
                            },
                            stts: rle_stts(&durations),
                            ctts: ctts_info.map(|(neg, offs)| rle_ctts(neg, &offs)),
                            stsc: rle_stsc(&self.video_samples),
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
                            sbgp: Vec::new(),
                            sgpd: Vec::new(),
                        },
                    },
                },
                udta: None,
                meta: None,
            });
            next_track_id += 1;
        }

        if let Some(acfg) = &self.audio_cfg
            && !self.audio_samples.is_empty()
        {
            let sample_points: Vec<(u64, i64, Option<u32>)> = self
                .audio_samples
                .iter()
                .map(|s| (s.dts_ticks, s.pts_ticks, s.intrinsic_duration_ticks))
                .collect();
            let default_audio_step = acfg.default_sample_ticks.max(1);
            let mut audio_cadence = CadenceTracker::default();
            let SampleTimings {
                durations,
                total_duration: media_duration_ticks,
                ..
            } = compute_sample_timings(
                &sample_points,
                default_audio_step,
                max_steady_sample_step_ticks(acfg.timescale.max(1)),
                &mut audio_cadence,
                None,
            );
            let track_duration_movie = u64::try_from(
                (u128::from(media_duration_ticks) * u128::from(MOVIE_TIMESCALE))
                    / u128::from(acfg.timescale.max(1)),
            )
            .unwrap_or(u64::MAX);
            let delay_ns = self
                .audio_first_dts_ns
                .unwrap_or(base_dts_ns)
                .saturating_sub(base_dts_ns);
            let delay_movie_ticks = rescale_ns_to_ticks(delay_ns, MOVIE_TIMESCALE);
            let tkhd_duration = delay_movie_ticks.saturating_add(track_duration_movie);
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
                timescale: NonZeroU32::new(acfg.timescale.max(1)).expect("non-zero"),
                duration: media_duration_ticks,
                language: *b"und",
            };
            tracks.push(TrackBox {
                tkhd,
                tref: None,
                edts: build_edit_box(delay_movie_ticks, track_duration_movie),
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
                            stts: rle_stts(&durations),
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
                            stss: None,
                            sdtp: None,
                            sbgp: Vec::new(),
                            sgpd: Vec::new(),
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
            timescale: NonZeroU32::new(MOVIE_TIMESCALE).expect("non-zero"),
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

/// Configuration for streaming non-seekable [`Fmp4Muxer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fmp4MuxConfig {
    /// Target minimum fragment span in nanoseconds (`None` splits at every video keyframe, or
    /// every 2 seconds for audio-only streams).
    pub fragment_duration_ns: Option<u64>,
    /// Maximum fragment duration ceiling in nanoseconds before force-flushing a non-keyframe fragment.
    pub max_fragment_duration_ns: u64,
    /// Maximum buffered payload bytes per fragment before force-flushing.
    pub max_fragment_bytes: usize,
}

impl Default for Fmp4MuxConfig {
    fn default() -> Self {
        Self {
            fragment_duration_ns: None,
            max_fragment_duration_ns: DEFAULT_MAX_FRAGMENT_DURATION_NS,
            max_fragment_bytes: DEFAULT_MAX_FRAGMENT_BYTES,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct FragmentTrackBuffer {
    pub(crate) next_dts_ticks: u64,
    pub(crate) cadence: CadenceTracker,
    pub(crate) first_dts_ns: Option<u64>,
    pub(crate) samples: Vec<BufferedSample>,
}

/// Streaming non-seekable fragmented MP4 (fMP4 / ISO 14496-12 §8.8) muxer.
///
/// Buffers incoming frames until the initialization tracks (`ftyp` + `moov`/`mvex`) are established,
/// then emits self-contained `[moof][mdat]` fragments on keyframes (or duration thresholds) without
/// requiring seekability — suitable for both files and stdout (`-`).
pub struct Fmp4Muxer<W: Write> {
    writer: W,
    config: Fmp4MuxConfig,
    init_written: bool,
    video_track_id: Option<u32>,
    audio_track_id: Option<u32>,
    video_cfg: Option<MuxVideoConfig>,
    audio_cfg: Option<MuxAudioConfig>,
    base_dts_ns: Option<u64>,
    fragment_seq: u32,
    video_buf: FragmentTrackBuffer,
    audio_buf: FragmentTrackBuffer,
    pending_bytes: usize,
    stats: Mp4MuxStats,
    finished: bool,
}

impl<W: Write> Fmp4Muxer<W> {
    pub fn new(writer: W, config: Fmp4MuxConfig) -> Self {
        Self {
            writer,
            config,
            init_written: false,
            video_track_id: None,
            audio_track_id: None,
            video_cfg: None,
            audio_cfg: None,
            base_dts_ns: None,
            fragment_seq: 0,
            video_buf: FragmentTrackBuffer::default(),
            audio_buf: FragmentTrackBuffer::default(),
            pending_bytes: 0,
            stats: Mp4MuxStats::default(),
            finished: false,
        }
    }

    fn ensure_init_segment(&mut self) -> Mp4AdapterResult<()> {
        if self.init_written {
            return Ok(());
        }
        let include_video = self.video_cfg.is_some();
        let include_audio = self.audio_cfg.is_some();
        let (init_bytes, video_track_id, audio_track_id) = build_fmp4_init_segment(
            self.video_cfg.as_ref(),
            self.audio_cfg.as_ref(),
            include_video,
            include_audio,
        )?;
        self.video_track_id = video_track_id;
        self.audio_track_id = audio_track_id;

        self.writer.write_all(&init_bytes)?;
        self.writer.flush()?;
        self.stats.bytes_written += init_bytes.len() as u64;
        self.init_written = true;
        Ok(())
    }

    fn flush_fragment(
        &mut self,
        next_video_dts_ns: Option<u64>,
        next_audio_dts_ns: Option<u64>,
    ) -> Mp4AdapterResult<()> {
        if self.video_buf.samples.is_empty() && self.audio_buf.samples.is_empty() {
            return Ok(());
        }
        self.ensure_init_segment()?;
        if self.base_dts_ns.is_none() {
            self.base_dts_ns = match (self.video_buf.first_dts_ns, self.audio_buf.first_dts_ns) {
                (Some(v), Some(a)) => Some(v.min(a)),
                (Some(v), None) => Some(v),
                (None, Some(a)) => Some(a),
                (None, None) => None,
            };
        }
        let base_ns = self.base_dts_ns.unwrap_or(0);

        let mut prepared: Vec<PreparedTraf> = Vec::with_capacity(2);
        let mut mdat_payload = BytesMut::new();

        if let Some(track_id) = self.video_track_id
            && !self.video_buf.samples.is_empty()
        {
            let (traf, payload_len, _) = prepare_track_fragment(
                track_id,
                VIDEO_TIMESCALE,
                DEFAULT_VIDEO_STEP_TICKS,
                base_ns,
                next_video_dts_ns,
                &mut self.video_buf,
                &mut mdat_payload,
            )?;
            self.stats.video_frames += traf.truns[0].samples.len() as u64;
            prepared.push(PreparedTraf { traf, payload_len });
        } else {
            self.video_buf.samples.clear();
        }

        if let Some(track_id) = self.audio_track_id
            && !self.audio_buf.samples.is_empty()
        {
            let (timescale, default_step) = self.audio_cfg.as_ref().map_or((48_000, 960), |c| {
                (c.timescale, c.default_sample_ticks.max(1))
            });
            let (traf, payload_len, _) = prepare_track_fragment(
                track_id,
                timescale,
                default_step,
                base_ns,
                next_audio_dts_ns,
                &mut self.audio_buf,
                &mut mdat_payload,
            )?;
            self.stats.audio_frames += traf.truns[0].samples.len() as u64;
            prepared.push(PreparedTraf { traf, payload_len });
        } else {
            self.audio_buf.samples.clear();
        }

        self.pending_bytes = 0;

        if prepared.is_empty() {
            return Ok(());
        }

        self.fragment_seq += 1;
        let frag_bytes = encode_fmp4_fragment(self.fragment_seq, prepared, &mdat_payload)?;
        self.writer.write_all(&frag_bytes)?;
        self.writer.flush()?;

        self.stats.bytes_written += frag_bytes.len() as u64;
        self.stats.fragments_written += 1;
        Ok(())
    }

    fn should_split_on_video_keyframe(&self, frame_dts_ns: u64) -> bool {
        let Some(first) = self.video_buf.samples.first() else {
            return false;
        };
        match self.config.fragment_duration_ns {
            Some(min_dur) => frame_dts_ns.saturating_sub(first.dts_ns) >= min_dur,
            None => true,
        }
    }

    fn should_force_split_video(&self, frame_dts_ns: u64, next_sample_bytes: usize) -> bool {
        let Some(first) = self.video_buf.samples.first() else {
            return false;
        };
        frame_dts_ns.saturating_sub(first.dts_ns) >= self.config.max_fragment_duration_ns
            || self.pending_bytes.saturating_add(next_sample_bytes) > self.config.max_fragment_bytes
    }

    fn should_split_on_audio(&self, frame_dts_ns: u64, next_sample_bytes: usize) -> bool {
        let Some(first) = self.audio_buf.samples.first() else {
            return false;
        };
        if self.pending_bytes.saturating_add(next_sample_bytes) > self.config.max_fragment_bytes {
            return true;
        }
        if self.video_cfg.is_some() {
            return frame_dts_ns.saturating_sub(first.dts_ns)
                >= self.config.max_fragment_duration_ns;
        }
        let threshold = self
            .config
            .fragment_duration_ns
            .unwrap_or(DEFAULT_FRAGMENT_DURATION_NS)
            .min(self.config.max_fragment_duration_ns);
        frame_dts_ns.saturating_sub(first.dts_ns) >= threshold
    }

    /// Push one [`MediaFrame`] into the fragmented MP4 muxer.
    pub fn write_frame(&mut self, frame: &MediaFrame) -> Mp4AdapterResult<()> {
        if self.finished {
            return Err(Mp4AdapterError::InvalidFragment(
                "cannot write frames to finished Fmp4Muxer".to_owned(),
            ));
        }
        match frame {
            MediaFrame::VideoConfig {
                config, layer_id, ..
            } => {
                if let Some(existing) = &self.video_cfg
                    && existing.selected_layer.as_deref() != layer_id.as_deref()
                {
                    return Ok(());
                }
                let (entry, width, height, _) = encode_video_sample_entry(config)?;
                if self.init_written {
                    if self
                        .video_cfg
                        .as_ref()
                        .is_some_and(|existing| existing.entry == entry)
                        && self.video_track_id.is_some()
                    {
                        return Ok(());
                    }
                    return Err(Mp4AdapterError::UnsupportedCodec(
                        "incompatible mid-stream VideoConfig reconfiguration after fMP4 initialization"
                            .to_owned(),
                    ));
                }
                if !self.video_buf.samples.is_empty()
                    && let Some(existing) = &self.video_cfg
                {
                    if existing.entry == entry {
                        return Ok(());
                    }
                    return Err(Mp4AdapterError::UnsupportedCodec(
                        "incompatible pre-init VideoConfig change after video samples were buffered"
                            .to_owned(),
                    ));
                }
                self.video_cfg = Some(MuxVideoConfig {
                    entry,
                    width,
                    height,
                    selected_layer: layer_id.clone(),
                });
            }
            MediaFrame::AudioConfig { config, .. } => {
                let acfg = build_mux_audio_config(config)?;
                if self.init_written {
                    if self.audio_cfg.as_ref().is_some_and(|existing| {
                        existing.entry == acfg.entry && existing.timescale == acfg.timescale
                    }) && self.audio_track_id.is_some()
                    {
                        return Ok(());
                    }
                    return Err(Mp4AdapterError::UnsupportedCodec(
                        "incompatible mid-stream AudioConfig reconfiguration after fMP4 initialization"
                            .to_owned(),
                    ));
                }
                if !self.audio_buf.samples.is_empty()
                    && let Some(existing) = &self.audio_cfg
                {
                    if existing.entry == acfg.entry && existing.timescale == acfg.timescale {
                        return Ok(());
                    }
                    return Err(Mp4AdapterError::UnsupportedCodec(
                        "incompatible pre-init AudioConfig change after audio samples were buffered"
                            .to_owned(),
                    ));
                }
                self.audio_cfg = Some(acfg);
            }
            MediaFrame::Video {
                frame_info,
                payload,
            } => {
                if self.init_written && self.video_track_id.is_none() {
                    return Err(Mp4AdapterError::InvalidFragment(
                        "received video sample after fMP4 initialization without a video track"
                            .to_owned(),
                    ));
                }
                let Some(cfg) = &self.video_cfg else {
                    return Ok(());
                };
                if cfg.selected_layer.as_deref() != frame_info.layer_id.as_deref() {
                    return Ok(());
                }
                let is_sync = frame_info.frame_type == FrameType::KeyFrame;
                let dts_ns = frame_info.timestamp.dts();
                let encoded = encode_video_sample_payload(payload)?;
                if (is_sync && self.should_split_on_video_keyframe(dts_ns))
                    || self.should_force_split_video(dts_ns, encoded.len())
                {
                    self.flush_fragment(Some(dts_ns), None)?;
                }
                self.pending_bytes += encoded.len();
                self.video_buf.first_dts_ns.get_or_insert(dts_ns);
                self.video_buf.samples.push(BufferedSample {
                    dts_ns,
                    pts_ns: frame_info.timestamp.pts(),
                    is_sync,
                    intrinsic_duration_ticks: None,
                    payload: encoded,
                });
            }
            MediaFrame::Audio {
                frame_info,
                payload,
            } => {
                if self.init_written && self.audio_track_id.is_none() {
                    return Err(Mp4AdapterError::InvalidFragment(
                        "received audio sample after fMP4 initialization without an audio track"
                            .to_owned(),
                    ));
                }
                let Some(acfg) = &self.audio_cfg else {
                    return Ok(());
                };
                let intrinsic = audio_sample_intrinsic_ticks(acfg, payload);
                let dts_ns = frame_info.timestamp_nano;
                if self.should_split_on_audio(dts_ns, payload.len()) {
                    self.flush_fragment(None, Some(dts_ns))?;
                }
                self.pending_bytes += payload.len();
                self.audio_buf.first_dts_ns.get_or_insert(dts_ns);
                self.audio_buf.samples.push(BufferedSample {
                    dts_ns,
                    pts_ns: dts_ns,
                    is_sync: true,
                    intrinsic_duration_ticks: intrinsic,
                    payload: payload.clone(),
                });
            }
            MediaFrame::Metadata { .. } => {}
        }
        Ok(())
    }

    /// Flush any remaining buffered samples as a final `[moof][mdat]` fragment.
    pub fn finish(mut self) -> Mp4AdapterResult<Mp4MuxStats> {
        self.finished = true;
        if !self.video_buf.samples.is_empty() || !self.audio_buf.samples.is_empty() {
            self.flush_fragment(None, None)?;
        } else if !self.init_written {
            return Err(Mp4AdapterError::NoSupportedTracks);
        }
        self.writer.flush()?;
        Ok(self.stats)
    }
}

pub(crate) fn prepare_track_fragment(
    track_id: u32,
    timescale: u32,
    default_step_ticks: u32,
    base_ns: u64,
    next_dts_ns: Option<u64>,
    buf: &mut FragmentTrackBuffer,
    mdat_payload: &mut BytesMut,
) -> Mp4AdapterResult<(TrackFragmentBox, usize, u64)> {
    let mut sample_points = Vec::with_capacity(buf.samples.len());
    let mut cursor = buf.next_dts_ticks;
    for sample in &buf.samples {
        let mut dts = rescale_ns_to_ticks(sample.dts_ns.saturating_sub(base_ns), timescale);
        if dts < cursor {
            dts = cursor;
        }
        cursor = dts;
        let rel_pts_ns = i128::from(sample.pts_ns) - i128::from(base_ns);
        let pts = rescale_signed_ns_to_ticks(rel_pts_ns, timescale);
        sample_points.push((dts, pts, sample.intrinsic_duration_ticks));
    }

    let tfdt_base_ticks = sample_points[0].0;
    let last_sample_dts = sample_points.last().expect("non-empty").0;
    let last_intrinsic = sample_points.last().expect("non-empty").2;
    let next_dts_ticks = next_dts_ns
        .map(|ns| rescale_ns_to_ticks(ns.saturating_sub(base_ns), timescale).max(last_sample_dts));
    let SampleTimings {
        durations,
        ctts: ctts_info,
        total_duration,
    } = compute_sample_timings(
        &sample_points,
        default_step_ticks.max(1),
        max_steady_sample_step_ticks(timescale),
        &mut buf.cadence,
        next_dts_ticks,
    );

    let end_ticks = tfdt_base_ticks.saturating_add(total_duration);
    if next_dts_ticks.is_some() || last_intrinsic.is_some() {
        buf.next_dts_ticks = end_ticks;
    } else {
        // Do not let an unverified video fallback duration clamp subsequent real frame timestamps.
        buf.next_dts_ticks = last_sample_dts;
    }
    let committed_end_ns = base_ns.saturating_add(rescale_ticks_to_ns(end_ticks, timescale));

    let mut payload_len = 0usize;
    let mut trun_samples = Vec::with_capacity(buf.samples.len());
    let has_cts = ctts_info.is_some();
    let negative_cts = ctts_info.as_ref().is_some_and(|(neg, _)| *neg);

    for (idx, sample) in buf.samples.drain(..).enumerate() {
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
            base_media_decode_time: tfdt_base_ticks,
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
    Ok((traf, payload_len, committed_end_ns))
}
