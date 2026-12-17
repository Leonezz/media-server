use std::{
    collections::VecDeque,
    io::{Read, Seek, SeekFrom},
    num::NonZeroU64,
};

use bytes::{Bytes, BytesMut};
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{AudioCodecCommon, AudioFormat, AudioFrameInfo},
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};
use media_core::MediaFrame;
use mp4_formats::{
    boxes::{FileTypeBox, HandlerType, MovieBox, MovieFragmentBox, TrackBox, TrackExtendsBox},
    fourcc::FourCC,
    header::BoxHeader,
};
use wire_codec::{NaluPackaging, WireDecode};

use crate::{
    errors::{Mp4AdapterError, Mp4AdapterResult},
    fragment::{FragmentSample, FragmentTrackKind, TrackFragmentDefaults, resolve_moof_samples},
    timeline::{
        IndexedSample, compute_edit_shift_ns, expand_track_samples, normalize_timelines,
        u_ticks_to_ns,
    },
    track::{
        DecodedTrackConfig, build_stream_metadata, decode_sample_entry, extract_inband_h264_config,
        extract_inband_hevc_config,
    },
};

const MAX_IN_MEMORY_BOX_BYTES: u64 = 512 * 1024 * 1024;

/// Configuration controlling track selection in [`Mp4Demuxer`] and [`crate::stream::Fmp4StreamDemuxer`].
#[derive(Debug, Clone)]
pub struct Mp4DemuxConfig {
    pub video_track_id: Option<u32>,
    pub audio_track_id: Option<u32>,
    pub include_video: bool,
    pub include_audio: bool,
}

impl Default for Mp4DemuxConfig {
    fn default() -> Self {
        Self {
            video_track_id: None,
            audio_track_id: None,
            include_video: true,
            include_audio: true,
        }
    }
}

/// Summary metadata extracted from an opened MP4 / fMP4 source.
#[derive(Debug, Clone)]
pub struct Mp4FileInfo {
    pub major_brand: Option<String>,
    pub duration_ns: u64,
    pub is_fragmented: bool,
    pub video_track_id: Option<u32>,
    pub video_codec: Option<VideoCodecCommon>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub audio_track_id: Option<u32>,
    pub audio_codec: Option<AudioCodecCommon>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u8>,
    pub total_video_samples: usize,
    pub total_audio_samples: usize,
    pub has_b_frames: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct VideoDescriptionEntry {
    pub(crate) codec: VideoCodecCommon,
    pub(crate) config: VideoConfig,
    pub(crate) nalu_len_size: Option<u8>,
    pub(crate) width: Option<u32>,
    pub(crate) height: Option<u32>,
    pub(crate) inband_parameter_sets: bool,
    pub(crate) bitrate_bps: Option<u32>,
}

#[derive(Debug, Clone)]
pub(crate) struct AudioDescriptionEntry {
    pub(crate) codec: AudioCodecCommon,
    pub(crate) config: codec_common::audio::AudioConfig,
    pub(crate) format: AudioFormat,
    pub(crate) bitrate_bps: Option<u32>,
}

pub(crate) struct ActiveVideoState {
    pub(crate) track_id: u32,
    pub(crate) descriptions: Vec<VideoDescriptionEntry>,
    pub(crate) active_description_index: u32,
    pub(crate) codec: VideoCodecCommon,
    pub(crate) config: VideoConfig,
    pub(crate) nalu_len_size: Option<u8>,
    pub(crate) width: Option<u32>,
    pub(crate) height: Option<u32>,
    pub(crate) inband_parameter_sets: bool,
    pub(crate) bitrate_bps: Option<u32>,
    pub(crate) stbl_end_dts_ticks: u64,
    pub(crate) frag: TrackFragmentDefaults,
}

impl ActiveVideoState {
    fn entry_for(&self, index: u32) -> Mp4AdapterResult<&VideoDescriptionEntry> {
        index
            .checked_sub(1)
            .and_then(|i| self.descriptions.get(i as usize))
            .ok_or_else(|| {
                Mp4AdapterError::InvalidSampleTable(format!(
                    "track {} sample_description_index {index} out of range 1..={}",
                    self.track_id,
                    self.descriptions.len()
                ))
            })
    }

    pub(crate) fn activate_description(&mut self, index: u32) -> Mp4AdapterResult<()> {
        let desc = self.entry_for(index)?.clone();
        self.active_description_index = index;
        self.codec = desc.codec;
        self.config = desc.config;
        self.nalu_len_size = desc.nalu_len_size;
        self.width = desc.width;
        self.height = desc.height;
        self.inband_parameter_sets = desc.inband_parameter_sets;
        self.bitrate_bps = desc.bitrate_bps;
        Ok(())
    }
}

pub(crate) struct ActiveAudioState {
    pub(crate) track_id: u32,
    pub(crate) descriptions: Vec<AudioDescriptionEntry>,
    pub(crate) active_description_index: u32,
    pub(crate) codec: AudioCodecCommon,
    pub(crate) config: codec_common::audio::AudioConfig,
    pub(crate) format: AudioFormat,
    pub(crate) bitrate_bps: Option<u32>,
    pub(crate) stbl_end_dts_ticks: u64,
    pub(crate) frag: TrackFragmentDefaults,
}

impl ActiveAudioState {
    fn entry_for(&self, index: u32) -> Mp4AdapterResult<&AudioDescriptionEntry> {
        index
            .checked_sub(1)
            .and_then(|i| self.descriptions.get(i as usize))
            .ok_or_else(|| {
                Mp4AdapterError::InvalidSampleTable(format!(
                    "track {} sample_description_index {index} out of range 1..={}",
                    self.track_id,
                    self.descriptions.len()
                ))
            })
    }

    pub(crate) fn activate_description(&mut self, index: u32) -> Mp4AdapterResult<()> {
        let desc = self.entry_for(index)?.clone();
        self.active_description_index = index;
        self.codec = desc.codec;
        self.config = desc.config;
        self.format = desc.format;
        self.bitrate_bps = desc.bitrate_bps;
        Ok(())
    }
}

/// Seekable ISO BMFF / MP4 & fMP4 demuxer emitting DTS-interleaved [`MediaFrame`]s.
pub struct Mp4Demuxer<R> {
    reader: R,
    file_len: u64,
    file_info: Mp4FileInfo,
    startup_frames: Vec<MediaFrame>,
    queued: VecDeque<MediaFrame>,
    video: Option<ActiveVideoState>,
    video_samples: Vec<IndexedSample>,
    video_cursor: usize,
    audio: Option<ActiveAudioState>,
    audio_samples: Vec<IndexedSample>,
    audio_cursor: usize,
    all_trex: Vec<TrackExtendsBox>,
    fragment_start_pos: u64,
    fragment_cursor_pos: u64,
    pending_frag_samples: VecDeque<FragmentSample>,
    frag_timeline_shift_ns: Option<i128>,
}

impl<R: Read + Seek> Mp4Demuxer<R> {
    pub fn open(mut reader: R, config: Mp4DemuxConfig) -> Mp4AdapterResult<Self> {
        let file_len = reader.seek(SeekFrom::End(0))?;
        reader.seek(SeekFrom::Start(0))?;

        let mut ftyp: Option<FileTypeBox> = None;
        let mut moov: Option<MovieBox> = None;
        let mut first_moof_offset: Option<u64> = None;

        while let Some(header) = {
            let box_start = reader.stream_position()?;
            let hdr = BoxHeader::read_from_reader(&mut reader)?;
            if let Some(ref h) = hdr
                && h.box_type == FourCC::MOOF
                && first_moof_offset.is_none()
            {
                first_moof_offset = Some(box_start);
            }
            hdr
        } {
            let cur_pos = reader.stream_position()?;
            let payload_len = match header.payload_size {
                Some(sz) => sz,
                None => file_len.saturating_sub(cur_pos),
            };
            if (header.box_type == FourCC::FTYP || header.box_type == FourCC::STYP)
                && ftyp.is_none()
            {
                let bytes = read_box_payload(&mut reader, header.box_type, payload_len)?;
                ftyp = Some(FileTypeBox::decode_exact(bytes)?);
            } else if header.box_type == FourCC::MOOV && moov.is_none() {
                let bytes = read_box_payload(&mut reader, header.box_type, payload_len)?;
                moov = Some(MovieBox::decode_exact(bytes)?);
            } else {
                let skip = i64::try_from(payload_len).map_err(|_| {
                    Mp4AdapterError::InvalidSampleTable(
                        "MP4 box payload exceeds i64 seek range".to_owned(),
                    )
                })?;
                reader.seek(SeekFrom::Current(skip))?;
            }
            if header.payload_size.is_none() {
                break;
            }
        }

        let moov = moov.ok_or(Mp4AdapterError::MissingMoov)?;
        let (mut video_state, mut audio_state) = init_selected_tracks(&moov, &config)?;

        let mut video_samples = if let Some(ref v) = video_state {
            let trak = moov
                .tracks
                .iter()
                .find(|t| t.tkhd.track_id == v.track_id)
                .expect("selected video track exists");
            expand_track_samples(trak, moov.mvhd.timescale, Some(file_len))?
        } else {
            Vec::new()
        };

        let mut audio_samples = if let Some(ref a) = audio_state {
            let trak = moov
                .tracks
                .iter()
                .find(|t| t.tkhd.track_id == a.track_id)
                .expect("selected audio track exists");
            expand_track_samples(trak, moov.mvhd.timescale, Some(file_len))?
        } else {
            Vec::new()
        };

        match (video_state.is_some(), audio_state.is_some()) {
            (true, true) => {
                let mut slice = [&mut video_samples, &mut audio_samples];
                normalize_timelines(&mut slice);
            }
            (true, false) => {
                let mut slice = [&mut video_samples];
                normalize_timelines(&mut slice);
            }
            (false, true) => {
                let mut slice = [&mut audio_samples];
                normalize_timelines(&mut slice);
            }
            (false, false) => {}
        }

        if let Some(ref mut v) = video_state {
            v.frag.next_dts_ticks = v.stbl_end_dts_ticks;
        }
        if let Some(ref mut a) = audio_state {
            a.frag.next_dts_ticks = a.stbl_end_dts_ticks;
        }

        let is_fragmented = moov.has_mvex() || first_moof_offset.is_some();
        let duration_ns = compute_duration_ns(
            &moov,
            video_state.is_some().then_some(video_samples.as_slice()),
            audio_state.is_some().then_some(audio_samples.as_slice()),
        );
        let frame_rate = video_state.as_ref().and_then(|_| {
            let total_dur: u64 = video_samples.iter().map(|s| s.duration_ns).sum();
            (!video_samples.is_empty() && total_dur > 0)
                .then_some((video_samples.len() as f64) * 1_000_000_000.0 / (total_dur as f64))
        });
        let has_b_frames = video_samples.iter().any(|s| s.pts_ns != s.dts_ns);

        let startup_frames = build_startup_frames(
            video_state.as_ref(),
            audio_state.as_ref(),
            frame_rate,
            (duration_ns > 0).then_some(duration_ns as f64 / 1_000_000_000.0),
        );

        let file_info = Mp4FileInfo {
            major_brand: ftyp.map(|f| f.major_brand.to_string()),
            duration_ns,
            is_fragmented,
            video_track_id: video_state.as_ref().map(|v| v.track_id),
            video_codec: video_state.as_ref().map(|v| v.codec),
            width: video_state.as_ref().and_then(|v| v.width),
            height: video_state.as_ref().and_then(|v| v.height),
            audio_track_id: audio_state.as_ref().map(|a| a.track_id),
            audio_codec: audio_state.as_ref().map(|a| a.codec),
            sample_rate: audio_state.as_ref().map(|a| a.format.sample_rate.as_hz()),
            channels: audio_state.as_ref().map(|a| a.format.channels.count()),
            total_video_samples: video_samples.len(),
            total_audio_samples: audio_samples.len(),
            has_b_frames,
        };

        let all_trex = moov
            .mvex
            .as_ref()
            .map(|m| m.trexs.clone())
            .unwrap_or_default();
        let fragment_start_pos = first_moof_offset.unwrap_or(file_len);
        let queued = VecDeque::from(startup_frames.clone());

        Ok(Self {
            reader,
            file_len,
            file_info,
            startup_frames,
            queued,
            video: video_state,
            video_samples,
            video_cursor: 0,
            audio: audio_state,
            audio_samples,
            audio_cursor: 0,
            all_trex,
            fragment_start_pos,
            fragment_cursor_pos: fragment_start_pos,
            pending_frag_samples: VecDeque::new(),
            frag_timeline_shift_ns: None,
        })
    }

    pub fn file_info(&self) -> &Mp4FileInfo {
        &self.file_info
    }

    /// Reset all track and fragment cursors and re-queue initial `Metadata`/`VideoConfig`/`AudioConfig` frames.
    pub fn rewind(&mut self) -> Mp4AdapterResult<()> {
        self.video_cursor = 0;
        self.audio_cursor = 0;
        if let Some(ref mut v) = self.video {
            v.activate_description(1)?;
            v.frag.next_dts_ticks = v.stbl_end_dts_ticks;
        }
        if let Some(ref mut a) = self.audio {
            a.activate_description(1)?;
            a.frag.next_dts_ticks = a.stbl_end_dts_ticks;
        }
        self.fragment_cursor_pos = self.fragment_start_pos;
        self.pending_frag_samples.clear();
        self.frag_timeline_shift_ns = None;
        self.queued = VecDeque::from(self.startup_frames.clone());
        Ok(())
    }

    /// Read the next [`MediaFrame`] in DTS-interleaved order, or `Ok(None)` at EOF.
    pub fn next_frame(&mut self) -> Mp4AdapterResult<Option<MediaFrame>> {
        if let Some(frame) = self.queued.pop_front() {
            return Ok(Some(frame));
        }

        // 1. Drain any non-fragmented `stbl` samples first.
        let next_stbl_is_video = match (
            self.video_samples.get(self.video_cursor),
            self.audio_samples.get(self.audio_cursor),
        ) {
            (Some(vs), Some(aus)) => Some(vs.dts_ns <= aus.dts_ns),
            (Some(_), None) => Some(true),
            (None, Some(_)) => Some(false),
            (None, None) => None,
        };
        if let Some(is_video) = next_stbl_is_video {
            return if is_video {
                self.read_next_stbl_video()
            } else {
                self.read_next_stbl_audio()
            };
        }

        // 2. Drain `moof` fragments (fMP4 or hybrid MP4).
        if !self.file_info.is_fragmented {
            return Ok(None);
        }

        while self.pending_frag_samples.is_empty() {
            if !self.load_next_fragment()? {
                return Ok(None);
            }
        }

        let fs = self
            .pending_frag_samples
            .pop_front()
            .expect("pending fragment sample available");
        self.read_fragment_sample(fs)
    }

    fn read_next_stbl_video(&mut self) -> Mp4AdapterResult<Option<MediaFrame>> {
        let sample = self.video_samples[self.video_cursor];
        self.video_cursor += 1;
        self.reader.seek(SeekFrom::Start(sample.file_offset))?;
        let mut buf = BytesMut::zeroed(sample.size as usize);
        self.reader.read_exact(&mut buf)?;
        let raw = buf.freeze();

        let v = self.video.as_mut().expect("video state exists");
        let (cfg_opt, frame) = build_video_frame(v, raw, sample, true)?;
        if let Some(cfg) = cfg_opt {
            self.queued.push_back(frame);
            return Ok(Some(cfg));
        }
        Ok(Some(frame))
    }

    fn read_next_stbl_audio(&mut self) -> Mp4AdapterResult<Option<MediaFrame>> {
        let sample = self.audio_samples[self.audio_cursor];
        self.audio_cursor += 1;
        self.reader.seek(SeekFrom::Start(sample.file_offset))?;
        let mut buf = BytesMut::zeroed(sample.size as usize);
        self.reader.read_exact(&mut buf)?;
        let raw = buf.freeze();

        let a = self.audio.as_mut().expect("audio state exists");
        let (cfg_opt, frame) = build_audio_frame(a, raw, sample)?;
        if let Some(cfg) = cfg_opt {
            self.queued.push_back(frame);
            return Ok(Some(cfg));
        }
        Ok(Some(frame))
    }

    fn load_next_fragment(&mut self) -> Mp4AdapterResult<bool> {
        while self.fragment_cursor_pos < self.file_len {
            self.reader
                .seek(SeekFrom::Start(self.fragment_cursor_pos))?;
            let box_start = self.fragment_cursor_pos;
            let Some(header) = BoxHeader::read_from_reader(&mut self.reader)? else {
                self.fragment_cursor_pos = self.file_len;
                return Ok(false);
            };
            let after_hdr = self.reader.stream_position()?;
            let payload_len = match header.payload_size {
                Some(sz) => sz,
                None => self.file_len.saturating_sub(after_hdr),
            };
            let next_pos = after_hdr.saturating_add(payload_len).min(self.file_len);

            if header.box_type == FourCC::MOOF {
                let bytes = read_box_payload(&mut self.reader, FourCC::MOOF, payload_len)?;
                self.fragment_cursor_pos = next_pos;
                let moof = MovieFragmentBox::decode_exact(bytes)?;
                let mut resolved = resolve_moof_samples(
                    &moof,
                    box_start,
                    self.video.as_mut().map(|v| &mut v.frag),
                    self.audio.as_mut().map(|a| &mut a.frag),
                    &self.all_trex,
                )?;
                if resolved.is_empty() {
                    continue;
                }
                let shift = *self.frag_timeline_shift_ns.get_or_insert_with(|| {
                    let min_ts = resolved
                        .iter()
                        .map(|s| s.sample.dts_ns.min(s.sample.pts_ns))
                        .min()
                        .unwrap_or(0);
                    if min_ts < 0 { -min_ts } else { 0 }
                });
                if shift != 0 {
                    for s in &mut resolved {
                        s.sample.dts_ns += shift;
                        s.sample.pts_ns += shift;
                    }
                }
                self.pending_frag_samples.extend(resolved);
                return Ok(true);
            }

            self.fragment_cursor_pos = next_pos;
            if header.payload_size.is_none() {
                break;
            }
        }
        Ok(false)
    }

    fn read_fragment_sample(&mut self, fs: FragmentSample) -> Mp4AdapterResult<Option<MediaFrame>> {
        let end = fs
            .sample
            .file_offset
            .checked_add(u64::from(fs.sample.size))
            .ok_or_else(|| Mp4AdapterError::InvalidFragment("sample offset overflow".into()))?;
        if end > self.file_len {
            let track_id = match fs.kind {
                FragmentTrackKind::Video => self.video.as_ref().map_or(0, |v| v.track_id),
                FragmentTrackKind::Audio => self.audio.as_ref().map_or(0, |a| a.track_id),
            };
            return Err(Mp4AdapterError::SampleOutOfBounds {
                track_id,
                sample_index: 0,
                offset: fs.sample.file_offset,
                size: fs.sample.size,
                file_len: self.file_len,
            });
        }

        self.reader.seek(SeekFrom::Start(fs.sample.file_offset))?;
        let mut buf = BytesMut::zeroed(fs.sample.size as usize);
        self.reader.read_exact(&mut buf)?;
        let raw = buf.freeze();

        match fs.kind {
            FragmentTrackKind::Video => {
                let v = self.video.as_mut().expect("video state exists");
                let (cfg_opt, frame) = build_video_frame(v, raw, fs.sample, fs.flags_explicit)?;
                if let Some(cfg) = cfg_opt {
                    self.queued.push_back(frame);
                    return Ok(Some(cfg));
                }
                Ok(Some(frame))
            }
            FragmentTrackKind::Audio => {
                let a = self.audio.as_mut().expect("audio state exists");
                let (cfg_opt, frame) = build_audio_frame(a, raw, fs.sample)?;
                if let Some(cfg) = cfg_opt {
                    self.queued.push_back(frame);
                    return Ok(Some(cfg));
                }
                Ok(Some(frame))
            }
        }
    }
}

pub(crate) fn init_selected_tracks(
    moov: &MovieBox,
    config: &Mp4DemuxConfig,
) -> Mp4AdapterResult<(Option<ActiveVideoState>, Option<ActiveAudioState>)> {
    let video_pair = if config.include_video {
        select_track(
            &moov.tracks,
            HandlerType::Video,
            config.video_track_id,
            "video",
        )?
    } else {
        None
    };
    let audio_pair = if config.include_audio {
        select_track(
            &moov.tracks,
            HandlerType::Audio,
            config.audio_track_id,
            "audio",
        )?
    } else {
        None
    };

    if video_pair.is_none() && audio_pair.is_none() {
        return Err(Mp4AdapterError::NoSupportedTracks);
    }

    let video_state = if let Some((trak, decoded_entries)) = video_pair {
        let descriptions: Vec<VideoDescriptionEntry> = decoded_entries
            .into_iter()
            .map(|decoded| {
                let DecodedTrackConfig::Video {
                    codec,
                    config: vcfg,
                    nalu_len_size,
                    width,
                    height,
                    inband_parameter_sets,
                    bitrate_bps,
                } = decoded
                else {
                    unreachable!("select_track verified video entries")
                };
                VideoDescriptionEntry {
                    codec,
                    config: vcfg,
                    nalu_len_size,
                    width,
                    height,
                    inband_parameter_sets,
                    bitrate_bps,
                }
            })
            .collect();
        let first = descriptions[0].clone();
        let stsd_entry_count = u32::try_from(descriptions.len()).unwrap_or(u32::MAX);
        let track_id = trak.tkhd.track_id;
        let trex = moov
            .mvex
            .as_ref()
            .and_then(|m| m.trex_for_track(track_id))
            .copied();
        let edit_shift_ns = compute_edit_shift_ns(trak, moov.mvhd.timescale);
        let stbl_end_dts_ticks = sum_stts_ticks(trak);
        Some(ActiveVideoState {
            track_id,
            descriptions,
            active_description_index: 1,
            codec: first.codec,
            config: first.config,
            nalu_len_size: first.nalu_len_size,
            width: first.width,
            height: first.height,
            inband_parameter_sets: first.inband_parameter_sets,
            bitrate_bps: first.bitrate_bps,
            stbl_end_dts_ticks,
            frag: TrackFragmentDefaults {
                track_id,
                timescale: trak.mdia.mdhd.timescale,
                edit_shift_ns,
                trex,
                next_dts_ticks: stbl_end_dts_ticks,
                stsd_entry_count,
            },
        })
    } else {
        None
    };

    let audio_state = if let Some((trak, decoded_entries)) = audio_pair {
        let descriptions: Vec<AudioDescriptionEntry> = decoded_entries
            .into_iter()
            .map(|decoded| {
                let DecodedTrackConfig::Audio {
                    codec,
                    config: acfg,
                    format,
                    bitrate_bps,
                } = decoded
                else {
                    unreachable!("select_track verified audio entries")
                };
                AudioDescriptionEntry {
                    codec,
                    config: acfg,
                    format,
                    bitrate_bps,
                }
            })
            .collect();
        let first = descriptions[0].clone();
        let stsd_entry_count = u32::try_from(descriptions.len()).unwrap_or(u32::MAX);
        let track_id = trak.tkhd.track_id;
        let trex = moov
            .mvex
            .as_ref()
            .and_then(|m| m.trex_for_track(track_id))
            .copied();
        let edit_shift_ns = compute_edit_shift_ns(trak, moov.mvhd.timescale);
        let stbl_end_dts_ticks = sum_stts_ticks(trak);
        Some(ActiveAudioState {
            track_id,
            descriptions,
            active_description_index: 1,
            codec: first.codec,
            config: first.config,
            format: first.format,
            bitrate_bps: first.bitrate_bps,
            stbl_end_dts_ticks,
            frag: TrackFragmentDefaults {
                track_id,
                timescale: trak.mdia.mdhd.timescale,
                edit_shift_ns,
                trex,
                next_dts_ticks: stbl_end_dts_ticks,
                stsd_entry_count,
            },
        })
    } else {
        None
    };

    Ok((video_state, audio_state))
}

fn sum_stts_ticks(track: &TrackBox) -> u64 {
    track
        .mdia
        .minf
        .stbl
        .stts
        .entries
        .iter()
        .fold(0u64, |acc, e| {
            acc.saturating_add(u64::from(e.sample_count).saturating_mul(u64::from(e.sample_delta)))
        })
}

pub(crate) fn build_startup_frames(
    video: Option<&ActiveVideoState>,
    audio: Option<&ActiveAudioState>,
    frame_rate: Option<f64>,
    duration_secs: Option<f64>,
) -> Vec<MediaFrame> {
    let v_meta = video.map(|v| DecodedTrackConfig::Video {
        codec: v.codec,
        config: v.config.clone(),
        nalu_len_size: v.nalu_len_size,
        width: v.width,
        height: v.height,
        inband_parameter_sets: v.inband_parameter_sets,
        bitrate_bps: v.bitrate_bps,
    });
    let a_meta = audio.map(|a| DecodedTrackConfig::Audio {
        codec: a.codec,
        config: a.config.clone(),
        format: a.format,
        bitrate_bps: a.bitrate_bps,
    });
    let metadata =
        build_stream_metadata(v_meta.as_ref(), a_meta.as_ref(), frame_rate, duration_secs);

    let mut startup_frames = Vec::with_capacity(3);
    startup_frames.push(MediaFrame::Metadata {
        timestamp_nano: 0,
        metadata: Box::new(metadata),
    });
    if let Some(v) = video {
        startup_frames.push(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(v.config.clone()),
            layer_id: None,
        });
    }
    if let Some(a) = audio {
        startup_frames.push(MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: a.format,
            config: Box::new(a.config.clone()),
        });
    }
    startup_frames
}

pub(crate) fn build_video_frame(
    v: &mut ActiveVideoState,
    raw: Bytes,
    sample: IndexedSample,
    flags_explicit: bool,
) -> Mp4AdapterResult<(Option<MediaFrame>, MediaFrame)> {
    let desc_changed = sample.sample_description_index != v.active_description_index;
    let (codec, len_bytes, inband_parameter_sets) = if desc_changed {
        let desc = v.entry_for(sample.sample_description_index)?;
        (
            desc.codec,
            desc.nalu_len_size.unwrap_or(4),
            desc.inband_parameter_sets,
        )
    } else {
        let _ = v.entry_for(sample.sample_description_index)?;
        (
            v.codec,
            v.nalu_len_size.unwrap_or(4),
            v.inband_parameter_sets,
        )
    };
    let unit = codec_common::video::reader::parse_nal_units_zero_copy(
        raw,
        codec,
        NaluPackaging::LengthPrefixed { len_bytes },
    )?;

    let dts_ns = u64::try_from(sample.dts_ns.max(0)).unwrap_or(0);
    let pts_ns = u64::try_from(sample.pts_ns.max(0)).unwrap_or(dts_ns);

    let updated_cfg = if inband_parameter_sets {
        match &unit {
            VideoFrameUnit::H264 { nal_units } => extract_inband_h264_config(nal_units),
            VideoFrameUnit::Hevc { nal_units } => extract_inband_hevc_config(nal_units),
            _ => None,
        }
    } else {
        None
    };

    let is_key = if flags_explicit {
        sample.is_sync || unit.has_idr()
    } else {
        unit.has_idr()
            || (sample.is_sync && !matches!(codec, VideoCodecCommon::AVC | VideoCodecCommon::HEVC))
    };
    let frame_type = if is_key {
        FrameType::KeyFrame
    } else {
        FrameType::CodedFrames
    };
    let frame_info =
        VideoFrameInfo::new(codec, frame_type, MediaFrameTimestamp::new(pts_ns, dts_ns));
    let video_frame = MediaFrame::Video {
        frame_info,
        payload: unit,
    };

    if desc_changed {
        v.activate_description(sample.sample_description_index)?;
        if let Some(new_cfg) = updated_cfg {
            v.config = new_cfg;
        }
        let cfg_frame = MediaFrame::VideoConfig {
            timestamp_nano: dts_ns,
            config: Box::new(v.config.clone()),
            layer_id: None,
        };
        return Ok((Some(cfg_frame), video_frame));
    }

    if let Some(new_cfg) = updated_cfg
        && !v.config.same_decoder_config(&new_cfg)
    {
        v.config = new_cfg.clone();
        let cfg_frame = MediaFrame::VideoConfig {
            timestamp_nano: dts_ns,
            config: Box::new(new_cfg),
            layer_id: None,
        };
        return Ok((Some(cfg_frame), video_frame));
    }

    Ok((None, video_frame))
}

pub(crate) fn build_audio_frame(
    a: &mut ActiveAudioState,
    raw: Bytes,
    sample: IndexedSample,
) -> Mp4AdapterResult<(Option<MediaFrame>, MediaFrame)> {
    let dts_ns = u64::try_from(sample.dts_ns.max(0)).unwrap_or(0);
    let cfg_frame = if sample.sample_description_index != a.active_description_index {
        a.activate_description(sample.sample_description_index)?;
        Some(MediaFrame::AudioConfig {
            timestamp_nano: dts_ns,
            audio_format: a.format,
            config: Box::new(a.config.clone()),
        })
    } else {
        let _ = a.entry_for(sample.sample_description_index)?;
        None
    };

    let mut frame_info = AudioFrameInfo::new(
        a.codec,
        FrameType::CodedFrames,
        a.format.sample_rate,
        a.format.sample_format,
        a.format.channels,
        dts_ns,
    );
    frame_info.duration_nano = NonZeroU64::new(sample.duration_ns);
    let audio_frame = MediaFrame::Audio {
        frame_info,
        payload: raw,
    };
    Ok((cfg_frame, audio_frame))
}

pub(crate) fn read_box_payload<R: Read>(
    reader: &mut R,
    box_type: FourCC,
    payload_len: u64,
) -> Mp4AdapterResult<Bytes> {
    if payload_len > MAX_IN_MEMORY_BOX_BYTES {
        return Err(Mp4AdapterError::InvalidSampleTable(format!(
            "box {box_type} ({payload_len} bytes) exceeds in-memory cap"
        )));
    }
    let len = usize::try_from(payload_len).map_err(|_| {
        Mp4AdapterError::InvalidSampleTable(format!("box {box_type} too large to load in memory"))
    })?;
    let mut buf = BytesMut::zeroed(len);
    reader.read_exact(&mut buf)?;
    Ok(buf.freeze())
}

pub(crate) fn discard_box_payload<R: Read>(
    reader: &mut R,
    payload_len: Option<u64>,
) -> Mp4AdapterResult<()> {
    let mut scratch = [0u8; 16 * 1024];
    match payload_len {
        Some(mut rem) => {
            while rem > 0 {
                let to_read = (rem as usize).min(scratch.len());
                reader.read_exact(&mut scratch[..to_read])?;
                rem -= to_read as u64;
            }
        }
        None => loop {
            let n = reader.read(&mut scratch)?;
            if n == 0 {
                break;
            }
        },
    }
    Ok(())
}

fn decode_track_stsd_entries(
    trak: &TrackBox,
    desired_handler: HandlerType,
) -> Mp4AdapterResult<Vec<DecodedTrackConfig>> {
    let id = trak.tkhd.track_id;
    if trak.mdia.minf.stbl.stsd.entries.is_empty() {
        return Err(Mp4AdapterError::InvalidSampleTable(format!(
            "track {id} has empty stsd"
        )));
    }
    let mut decoded_entries = Vec::with_capacity(trak.mdia.minf.stbl.stsd.entries.len());
    for entry in &trak.mdia.minf.stbl.stsd.entries {
        let decoded = decode_sample_entry(entry)?;
        let matches_handler = matches!(
            (&desired_handler, &decoded),
            (HandlerType::Video, DecodedTrackConfig::Video { .. })
                | (HandlerType::Audio, DecodedTrackConfig::Audio { .. })
        );
        if !matches_handler {
            return Err(Mp4AdapterError::InvalidSampleTable(format!(
                "track {id} stsd entry does not match handler {:?}",
                trak.mdia.hdlr.handler_type
            )));
        }
        decoded_entries.push(decoded);
    }
    Ok(decoded_entries)
}

pub(crate) fn select_track<'a>(
    tracks: &'a [TrackBox],
    desired_handler: HandlerType,
    explicit_id: Option<u32>,
    label: &'static str,
) -> Mp4AdapterResult<Option<(&'a TrackBox, Vec<DecodedTrackConfig>)>> {
    if let Some(id) = explicit_id {
        let trak = tracks
            .iter()
            .find(|t| t.tkhd.track_id == id)
            .ok_or(Mp4AdapterError::TrackNotFound(id))?;
        if trak.mdia.hdlr.handler_type != desired_handler {
            return Err(Mp4AdapterError::UnsupportedCodec(format!(
                "requested {label} track {id} has handler {:?}",
                trak.mdia.hdlr.handler_type
            )));
        }
        let decoded = decode_track_stsd_entries(trak, desired_handler)?;
        return Ok(Some((trak, decoded)));
    }

    let mut last_err: Option<Mp4AdapterError> = None;
    // Prefer enabled tracks first, then fall back to disabled tracks of the same handler.
    for prefer_enabled in [true, false] {
        for trak in tracks {
            if trak.mdia.hdlr.handler_type != desired_handler {
                continue;
            }
            if prefer_enabled && !trak.tkhd.is_enabled() {
                continue;
            }
            if trak.mdia.minf.stbl.stsd.entries.is_empty() {
                continue;
            }
            match decode_track_stsd_entries(trak, desired_handler) {
                Ok(decoded) => return Ok(Some((trak, decoded))),
                Err(err) => {
                    tracing::debug!(
                        track_id = trak.tkhd.track_id,
                        %err,
                        "skipping unsupported MP4 track"
                    );
                    last_err = Some(err);
                }
            }
        }
    }

    if let Some(err) = last_err {
        tracing::warn!(%err, "no supported {label} track could be decoded");
    }
    Ok(None)
}

pub(crate) fn compute_duration_ns(
    moov: &MovieBox,
    video: Option<&[IndexedSample]>,
    audio: Option<&[IndexedSample]>,
) -> u64 {
    let mut max_end_ns = u_ticks_to_ns(moov.mvhd.duration, moov.mvhd.timescale);
    if max_end_ns == 0
        && let Some(mehd) = moov.mvex.as_ref().and_then(|m| m.mehd.as_ref())
    {
        max_end_ns = u_ticks_to_ns(mehd.fragment_duration, moov.mvhd.timescale);
    }
    for slice in [video, audio].into_iter().flatten() {
        if let Some(last) = slice.last() {
            let end = u64::try_from(last.pts_ns.max(last.dts_ns))
                .unwrap_or(0)
                .saturating_add(last.duration_ns);
            max_end_ns = max_end_ns.max(end);
        }
    }
    max_end_ns
}
