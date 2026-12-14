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
    track::{encode_audio_sample_entry, encode_video_sample_entry},
};

pub(crate) const MOVIE_TIMESCALE: u32 = 1_000;
pub(crate) const VIDEO_TIMESCALE: u32 = 90_000;
pub(crate) const DEFAULT_VIDEO_STEP_TICKS: u32 = 3_000; // ~30 fps at 90 kHz
pub(crate) const DEFAULT_FRAGMENT_DURATION_NS: u64 = 2_000_000_000; // 2s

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

pub(crate) fn encode_video_sample_payload(
    payload: &VideoFrameUnit,
    nalu_len_bytes: Option<u8>,
) -> Mp4AdapterResult<Bytes> {
    let packaging = match payload {
        VideoFrameUnit::H264 { .. } | VideoFrameUnit::Hevc { .. } => {
            NaluPackaging::LengthPrefixed {
                len_bytes: nalu_len_bytes.unwrap_or(4),
            }
        }
        VideoFrameUnit::Av1 { .. } | VideoFrameUnit::Vp8 { .. } | VideoFrameUnit::Vp9 { .. } => {
            NaluPackaging::LengthPrefixed { len_bytes: 4 }
        }
    };
    let mut buf = BytesMut::new();
    {
        let mut writer = ByteWriter::new(&mut buf);
        payload.encode_with(&mut writer, packaging)?;
    }
    Ok(buf.freeze())
}

#[derive(Debug, Clone)]
pub(crate) struct MuxVideoConfig {
    pub(crate) entry: SampleEntry,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) nalu_len_bytes: Option<u8>,
    pub(crate) selected_layer: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct MuxAudioConfig {
    pub(crate) entry: SampleEntry,
    pub(crate) timescale: u32,
}

#[derive(Debug, Clone)]
pub(crate) struct BufferedSample {
    pub(crate) dts_ns: u64,
    pub(crate) pts_ns: u64,
    pub(crate) is_sync: bool,
    pub(crate) payload: Bytes,
}

#[derive(Debug, Clone)]
struct StdSampleRecord {
    file_offset: u64,
    size: u32,
    dts_ticks: u64,
    pts_ticks: u64,
    is_sync: bool,
}

struct SampleTimings {
    durations: Vec<u32>,
    ctts: Option<(bool, Vec<i64>)>,
    total_duration: u64,
}

/// Computes per-sample `duration_ticks`, optional signed `cts_ticks`, and total duration in ticks
/// from a monotonic list of `(dts_ticks, pts_ticks)`.
fn compute_sample_timings(dts_pts: &[(u64, u64)], default_step_ticks: u32) -> SampleTimings {
    if dts_pts.is_empty() {
        return SampleTimings {
            durations: Vec::new(),
            ctts: None,
            total_duration: 0,
        };
    }

    let mut durations = Vec::with_capacity(dts_pts.len());
    let mut last_nonzero_dur = default_step_ticks.max(1);
    for idx in 0..dts_pts.len() {
        let dur = if idx + 1 < dts_pts.len() {
            let delta = dts_pts[idx + 1].0.saturating_sub(dts_pts[idx].0);
            let d32 = u32::try_from(delta).unwrap_or(u32::MAX);
            if d32 > 0 {
                last_nonzero_dur = d32;
            }
            d32
        } else {
            last_nonzero_dur
        };
        durations.push(dur);
    }

    let total_duration: u64 = durations.iter().map(|&d| u64::from(d)).sum();
    let mut cts_offsets = Vec::with_capacity(dts_pts.len());
    let mut any_nonzero_cts = false;
    let mut any_negative_cts = false;
    for &(dts, pts) in dts_pts {
        let cts = pts as i128 - dts as i128;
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

pub(crate) fn encode_styp_box() -> Mp4AdapterResult<Bytes> {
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
            default_sample_duration: (acfg.timescale / 50).max(1),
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
    audio_cfg: Option<MuxAudioConfig>,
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
        Self {
            writer,
            mdat_box_offset: 0,
            mdat_payload_bytes: 0,
            bytes_written: 0,
            header_written: false,
            video_cfg: None,
            audio_cfg: None,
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
        let rel_pts_ns = sample.pts_ns.saturating_sub(track_start_ns);

        let mut dts_ticks = rescale_ns_to_ticks(rel_dts_ns, VIDEO_TIMESCALE);
        if dts_ticks < self.video_last_dts_ticks {
            dts_ticks = self.video_last_dts_ticks;
        }
        self.video_last_dts_ticks = dts_ticks;
        let pts_ticks = rescale_ns_to_ticks(rel_pts_ns, VIDEO_TIMESCALE);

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
        });
        Ok(())
    }

    fn write_audio_sample(&mut self, sample: BufferedSample) -> Mp4AdapterResult<()> {
        let timescale = self
            .audio_cfg
            .as_ref()
            .ok_or_else(|| Mp4AdapterError::InvalidSampleTable("missing audio config".to_owned()))?
            .timescale;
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
            pts_ticks: dts_ticks,
            is_sync: true,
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
                let (entry, width, height, nalu_len_bytes) = encode_video_sample_entry(config)?;
                self.video_cfg = Some(MuxVideoConfig {
                    entry,
                    width,
                    height,
                    nalu_len_bytes,
                    selected_layer: layer_id.clone(),
                });
                self.flush_pending_video()?;
            }
            MediaFrame::AudioConfig { config, .. } => {
                let (entry, timescale) = encode_audio_sample_entry(2, config)?;
                self.audio_cfg = Some(MuxAudioConfig { entry, timescale });
                self.flush_pending_audio()?;
            }
            MediaFrame::Video {
                frame_info,
                payload,
            } => {
                if let Some(cfg) = &self.video_cfg {
                    if cfg.selected_layer.as_deref() != frame_info.layer_id.as_deref() {
                        return Ok(());
                    }
                    let encoded = encode_video_sample_payload(payload, cfg.nalu_len_bytes)?;
                    self.write_video_sample(BufferedSample {
                        dts_ns: frame_info.timestamp.dts(),
                        pts_ns: frame_info.timestamp.pts(),
                        is_sync: frame_info.frame_type == FrameType::KeyFrame,
                        payload: encoded,
                    })?;
                } else {
                    let encoded = encode_video_sample_payload(payload, None)?;
                    if self.pending_video.len() < 128 {
                        self.pending_video.push_back(BufferedSample {
                            dts_ns: frame_info.timestamp.dts(),
                            pts_ns: frame_info.timestamp.pts(),
                            is_sync: frame_info.frame_type == FrameType::KeyFrame,
                            payload: encoded,
                        });
                    }
                }
            }
            MediaFrame::Audio {
                frame_info,
                payload,
            } => {
                let sample = BufferedSample {
                    dts_ns: frame_info.timestamp_nano,
                    pts_ns: frame_info.timestamp_nano,
                    is_sync: true,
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
            let dts_pts: Vec<(u64, u64)> = self
                .video_samples
                .iter()
                .map(|s| (s.dts_ticks, s.pts_ticks))
                .collect();
            let SampleTimings {
                durations,
                ctts: ctts_info,
                total_duration: media_duration_ticks,
            } = compute_sample_timings(&dts_pts, DEFAULT_VIDEO_STEP_TICKS);
            let track_duration_movie = rescale_ns_to_ticks(
                ((u128::from(media_duration_ticks) * 1_000_000_000) / u128::from(VIDEO_TIMESCALE))
                    as u64,
                MOVIE_TIMESCALE,
            );
            let delay_ns = self
                .video_first_dts_ns
                .unwrap_or(base_dts_ns)
                .saturating_sub(base_dts_ns);
            let delay_movie_ticks = rescale_ns_to_ticks(delay_ns, MOVIE_TIMESCALE);
            max_movie_duration = max_movie_duration.max(delay_movie_ticks + track_duration_movie);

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
                track_duration_movie,
            );
            tkhd.duration = track_duration_movie;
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
                                entries: vec![vcfg.entry.clone()],
                            },
                            stts: rle_stts(&durations),
                            ctts: ctts_info.map(|(neg, offs)| rle_ctts(neg, &offs)),
                            stsc: SampleToChunkBox {
                                full_header: FullBoxHeader::new(0, 0),
                                entries: vec![StscEntry {
                                    first_chunk: NonZeroU32::new(1).expect("non-zero"),
                                    samples_per_chunk: 1,
                                    sample_description_index: NonZeroU32::new(1).expect("non-zero"),
                                }],
                            },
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
            let dts_pts: Vec<(u64, u64)> = self
                .audio_samples
                .iter()
                .map(|s| (s.dts_ticks, s.pts_ticks))
                .collect();
            let default_audio_step = (acfg.timescale / 50).max(1); // ~20ms default frame step
            let SampleTimings {
                durations,
                total_duration: media_duration_ticks,
                ..
            } = compute_sample_timings(&dts_pts, default_audio_step);
            let track_duration_movie = rescale_ns_to_ticks(
                ((u128::from(media_duration_ticks) * 1_000_000_000) / u128::from(acfg.timescale))
                    as u64,
                MOVIE_TIMESCALE,
            );
            let delay_ns = self
                .audio_first_dts_ns
                .unwrap_or(base_dts_ns)
                .saturating_sub(base_dts_ns);
            let delay_movie_ticks = rescale_ns_to_ticks(delay_ns, MOVIE_TIMESCALE);
            max_movie_duration = max_movie_duration.max(delay_movie_ticks + track_duration_movie);

            let sizes: Vec<u32> = self.audio_samples.iter().map(|s| s.size).collect();
            let offsets: Vec<u64> = self.audio_samples.iter().map(|s| s.file_offset).collect();
            let mut tkhd = TrackHeaderBox::default_audio(next_track_id, track_duration_movie);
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
                                entries: vec![acfg.entry.clone()],
                            },
                            stts: rle_stts(&durations),
                            ctts: None,
                            stsc: SampleToChunkBox {
                                full_header: FullBoxHeader::new(0, 0),
                                entries: vec![StscEntry {
                                    first_chunk: NonZeroU32::new(1).expect("non-zero"),
                                    samples_per_chunk: 1,
                                    sample_description_index: NonZeroU32::new(1).expect("non-zero"),
                                }],
                            },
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
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Fmp4MuxConfig {
    /// Target minimum fragment span in nanoseconds (`None` splits at every video keyframe, or
    /// every 2 seconds for audio-only streams).
    pub fragment_duration_ns: Option<u64>,
}

#[derive(Debug, Default)]
pub(crate) struct FragmentTrackBuffer {
    pub(crate) next_dts_ticks: u64,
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
            stats: Mp4MuxStats::default(),
            finished: false,
        }
    }

    fn ensure_init_segment(&mut self) -> Mp4AdapterResult<()> {
        if self.init_written {
            return Ok(());
        }
        let include_video = !self.video_buf.samples.is_empty() || self.audio_cfg.is_none();
        let include_audio = !self.audio_buf.samples.is_empty() || self.video_cfg.is_none();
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

    fn flush_fragment(&mut self) -> Mp4AdapterResult<()> {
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
            let (traf, payload_len) = prepare_track_fragment(
                track_id,
                VIDEO_TIMESCALE,
                DEFAULT_VIDEO_STEP_TICKS,
                base_ns,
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
            let timescale = self.audio_cfg.as_ref().map_or(48_000, |c| c.timescale);
            let default_step = (timescale / 50).max(1);
            let (traf, payload_len) = prepare_track_fragment(
                track_id,
                timescale,
                default_step,
                base_ns,
                &mut self.audio_buf,
                &mut mdat_payload,
            )?;
            self.stats.audio_frames += traf.truns[0].samples.len() as u64;
            prepared.push(PreparedTraf { traf, payload_len });
        } else {
            self.audio_buf.samples.clear();
        }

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

    fn should_split_audio_only(&self, frame_dts_ns: u64) -> bool {
        if self.video_cfg.is_some() {
            return false;
        }
        let Some(first) = self.audio_buf.samples.first() else {
            return false;
        };
        let threshold = self
            .config
            .fragment_duration_ns
            .unwrap_or(DEFAULT_FRAGMENT_DURATION_NS);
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
                if self.init_written {
                    return Ok(());
                }
                if let Some(existing) = &self.video_cfg
                    && existing.selected_layer.as_deref() != layer_id.as_deref()
                {
                    return Ok(());
                }
                let (entry, width, height, nalu_len_bytes) = encode_video_sample_entry(config)?;
                self.video_cfg = Some(MuxVideoConfig {
                    entry,
                    width,
                    height,
                    nalu_len_bytes,
                    selected_layer: layer_id.clone(),
                });
            }
            MediaFrame::AudioConfig { config, .. } => {
                if self.init_written {
                    return Ok(());
                }
                let (entry, timescale) = encode_audio_sample_entry(2, config)?;
                self.audio_cfg = Some(MuxAudioConfig { entry, timescale });
            }
            MediaFrame::Video {
                frame_info,
                payload,
            } => {
                let (selected_layer, nalu_len_bytes) = {
                    let Some(cfg) = &self.video_cfg else {
                        return Ok(());
                    };
                    (cfg.selected_layer.clone(), cfg.nalu_len_bytes)
                };
                if self.init_written && self.video_track_id.is_none() {
                    return Ok(());
                }
                if selected_layer.as_deref() != frame_info.layer_id.as_deref() {
                    return Ok(());
                }
                let is_sync = frame_info.frame_type == FrameType::KeyFrame;
                let dts_ns = frame_info.timestamp.dts();
                if is_sync && self.should_split_on_video_keyframe(dts_ns) {
                    self.flush_fragment()?;
                }
                let encoded = encode_video_sample_payload(payload, nalu_len_bytes)?;
                self.video_buf.first_dts_ns.get_or_insert(dts_ns);
                self.video_buf.samples.push(BufferedSample {
                    dts_ns,
                    pts_ns: frame_info.timestamp.pts(),
                    is_sync,
                    payload: encoded,
                });
            }
            MediaFrame::Audio {
                frame_info,
                payload,
            } => {
                if self.audio_cfg.is_none() {
                    return Ok(());
                }
                if self.init_written && self.audio_track_id.is_none() {
                    return Ok(());
                }
                let dts_ns = frame_info.timestamp_nano;
                if self.should_split_audio_only(dts_ns) {
                    self.flush_fragment()?;
                }
                self.audio_buf.first_dts_ns.get_or_insert(dts_ns);
                self.audio_buf.samples.push(BufferedSample {
                    dts_ns,
                    pts_ns: dts_ns,
                    is_sync: true,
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
            self.flush_fragment()?;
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
    buf: &mut FragmentTrackBuffer,
    mdat_payload: &mut BytesMut,
) -> Mp4AdapterResult<(TrackFragmentBox, usize)> {
    let mut dts_pts = Vec::with_capacity(buf.samples.len());
    let mut cursor = buf.next_dts_ticks;
    for sample in &buf.samples {
        let mut dts = rescale_ns_to_ticks(sample.dts_ns.saturating_sub(base_ns), timescale);
        if dts < cursor {
            dts = cursor;
        }
        cursor = dts;
        let pts = rescale_ns_to_ticks(sample.pts_ns.saturating_sub(base_ns), timescale);
        dts_pts.push((dts, pts));
    }

    let tfdt_base_ticks = dts_pts[0].0;
    let SampleTimings {
        durations,
        ctts: ctts_info,
        total_duration,
    } = compute_sample_timings(&dts_pts, default_step_ticks);
    buf.next_dts_ticks = tfdt_base_ticks + total_duration;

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
    Ok((traf, payload_len))
}
