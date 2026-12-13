use std::{
    collections::VecDeque,
    io::{Read, Seek, SeekFrom},
};

use bytes::BytesMut;
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{AudioCodecCommon, AudioFormat, AudioFrameInfo},
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};
use media_core::MediaFrame;
use mp4_formats::{
    boxes::{FileTypeBox, HandlerType, MovieBox, TrackBox},
    fourcc::FourCC,
    header::BoxHeader,
};
use wire_codec::{NaluPackaging, WireDecode};

use crate::{
    errors::{Mp4AdapterError, Mp4AdapterResult},
    timeline::{IndexedSample, expand_track_samples, normalize_timelines, u_ticks_to_ns},
    track::{
        DecodedTrackConfig, build_stream_metadata, decode_sample_entry, extract_inband_h264_config,
        extract_inband_hevc_config,
    },
};

/// Configuration controlling track selection in [`Mp4Demuxer`].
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

/// Summary metadata extracted from an opened MP4 file.
#[derive(Debug, Clone)]
pub struct Mp4FileInfo {
    pub major_brand: Option<String>,
    pub duration_ns: u64,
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

struct ActiveVideoTrack {
    _track_id: u32,
    codec: VideoCodecCommon,
    config: VideoConfig,
    nalu_len_size: Option<u8>,
    inband_parameter_sets: bool,
    samples: Vec<IndexedSample>,
    cursor: usize,
}

struct ActiveAudioTrack {
    _track_id: u32,
    codec: AudioCodecCommon,
    format: AudioFormat,
    samples: Vec<IndexedSample>,
    cursor: usize,
}

/// Seekable ISO BMFF / MP4 demuxer emitting DTS-interleaved [`MediaFrame`]s.
pub struct Mp4Demuxer<R> {
    reader: R,
    file_info: Mp4FileInfo,
    startup_frames: Vec<MediaFrame>,
    queued: VecDeque<MediaFrame>,
    video: Option<ActiveVideoTrack>,
    audio: Option<ActiveAudioTrack>,
}

impl<R: Read + Seek> Mp4Demuxer<R> {
    pub fn open(mut reader: R, config: Mp4DemuxConfig) -> Mp4AdapterResult<Self> {
        let file_len = reader.seek(SeekFrom::End(0))?;
        reader.seek(SeekFrom::Start(0))?;

        let mut ftyp: Option<FileTypeBox> = None;
        let mut moov: Option<MovieBox> = None;

        while let Some(header) = BoxHeader::read_from_reader(&mut reader)? {
            let cur_pos = reader.stream_position()?;
            let payload_len = match header.payload_size {
                Some(sz) => sz,
                None => file_len.saturating_sub(cur_pos),
            };
            if header.box_type == FourCC::FTYP && ftyp.is_none() {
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
            if moov.has_mvex() {
                return Err(Mp4AdapterError::FragmentedMp4Unsupported);
            }
            return Err(Mp4AdapterError::NoSupportedTracks);
        }

        let mut video_track = if let Some((trak, decoded)) = video_pair {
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
                unreachable!()
            };
            let samples = expand_track_samples(trak, moov.mvhd.timescale, Some(file_len))?;
            Some((
                trak.tkhd.track_id,
                codec,
                vcfg,
                nalu_len_size,
                width,
                height,
                inband_parameter_sets,
                bitrate_bps,
                samples,
            ))
        } else {
            None
        };

        let mut audio_track = if let Some((trak, decoded)) = audio_pair {
            let DecodedTrackConfig::Audio {
                codec,
                config: acfg,
                format,
                bitrate_bps,
            } = decoded
            else {
                unreachable!()
            };
            let samples = expand_track_samples(trak, moov.mvhd.timescale, Some(file_len))?;
            Some((
                trak.tkhd.track_id,
                codec,
                acfg,
                format,
                bitrate_bps,
                samples,
            ))
        } else {
            None
        };

        let total_v_samples = video_track.as_ref().map_or(0, |t| t.8.len());
        let total_a_samples = audio_track.as_ref().map_or(0, |t| t.5.len());
        if moov.has_mvex() && total_v_samples == 0 && total_a_samples == 0 {
            return Err(Mp4AdapterError::FragmentedMp4Unsupported);
        }

        match (video_track.as_mut(), audio_track.as_mut()) {
            (Some(v), Some(a)) => {
                let mut slice = [&mut v.8, &mut a.5];
                normalize_timelines(&mut slice);
            }
            (Some(v), None) => {
                let mut slice = [&mut v.8];
                normalize_timelines(&mut slice);
            }
            (None, Some(a)) => {
                let mut slice = [&mut a.5];
                normalize_timelines(&mut slice);
            }
            (None, None) => {}
        }

        let duration_ns = compute_duration_ns(
            &moov,
            video_track.as_ref().map(|v| v.8.as_slice()),
            audio_track.as_ref().map(|a| a.5.as_slice()),
        );
        let frame_rate = video_track.as_ref().and_then(|v| {
            let total_dur: u64 = v.8.iter().map(|s| s.duration_ns).sum();
            (!v.8.is_empty() && total_dur > 0)
                .then_some((v.8.len() as f64) * 1_000_000_000.0 / (total_dur as f64))
        });
        let has_b_frames = video_track
            .as_ref()
            .is_some_and(|v| v.8.iter().any(|s| s.pts_ns != s.dts_ns));

        let v_meta = video_track.as_ref().map(|v| DecodedTrackConfig::Video {
            codec: v.1,
            config: v.2.clone(),
            nalu_len_size: v.3,
            width: v.4,
            height: v.5,
            inband_parameter_sets: v.6,
            bitrate_bps: v.7,
        });
        let a_meta = audio_track.as_ref().map(|a| DecodedTrackConfig::Audio {
            codec: a.1,
            config: a.2.clone(),
            format: a.3,
            bitrate_bps: a.4,
        });
        let metadata = build_stream_metadata(
            v_meta.as_ref(),
            a_meta.as_ref(),
            frame_rate,
            (duration_ns > 0).then_some(duration_ns as f64 / 1_000_000_000.0),
        );

        let mut startup_frames = Vec::with_capacity(3);
        startup_frames.push(MediaFrame::Metadata {
            timestamp_nano: 0,
            metadata: Box::new(metadata),
        });
        if let Some(ref v) = video_track {
            startup_frames.push(MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(v.2.clone()),
                layer_id: None,
            });
        }
        if let Some(ref a) = audio_track {
            startup_frames.push(MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: a.3,
                config: Box::new(a.2.clone()),
            });
        }

        let file_info = Mp4FileInfo {
            major_brand: ftyp.map(|f| f.major_brand.to_string()),
            duration_ns,
            video_track_id: video_track.as_ref().map(|v| v.0),
            video_codec: video_track.as_ref().map(|v| v.1),
            width: video_track.as_ref().and_then(|v| v.4),
            height: video_track.as_ref().and_then(|v| v.5),
            audio_track_id: audio_track.as_ref().map(|a| a.0),
            audio_codec: audio_track.as_ref().map(|a| a.1),
            sample_rate: audio_track.as_ref().map(|a| a.3.sample_rate.as_hz()),
            channels: audio_track.as_ref().map(|a| a.3.channels.count()),
            total_video_samples: total_v_samples,
            total_audio_samples: total_a_samples,
            has_b_frames,
        };

        let queued = VecDeque::from(startup_frames.clone());
        Ok(Self {
            reader,
            file_info,
            startup_frames,
            queued,
            video: video_track.map(|v| ActiveVideoTrack {
                _track_id: v.0,
                codec: v.1,
                config: v.2,
                nalu_len_size: v.3,
                inband_parameter_sets: v.6,
                samples: v.8,
                cursor: 0,
            }),
            audio: audio_track.map(|a| ActiveAudioTrack {
                _track_id: a.0,
                codec: a.1,
                format: a.3,
                samples: a.5,
                cursor: 0,
            }),
        })
    }

    pub fn file_info(&self) -> &Mp4FileInfo {
        &self.file_info
    }

    /// Reset all track cursors and re-queue initial `Metadata`/`VideoConfig`/`AudioConfig` frames.
    pub fn rewind(&mut self) -> Mp4AdapterResult<()> {
        if let Some(ref mut v) = self.video {
            v.cursor = 0;
        }
        if let Some(ref mut a) = self.audio {
            a.cursor = 0;
        }
        self.queued = VecDeque::from(self.startup_frames.clone());
        Ok(())
    }

    /// Read the next [`MediaFrame`] in DTS-interleaved order, or `Ok(None)` at EOF.
    pub fn next_frame(&mut self) -> Mp4AdapterResult<Option<MediaFrame>> {
        if let Some(frame) = self.queued.pop_front() {
            return Ok(Some(frame));
        }

        let next_is_video = match (&self.video, &self.audio) {
            (Some(v), Some(a)) => match (v.samples.get(v.cursor), a.samples.get(a.cursor)) {
                (Some(vs), Some(aus)) => vs.dts_ns <= aus.dts_ns,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => return Ok(None),
            },
            (Some(v), None) => {
                if v.cursor < v.samples.len() {
                    true
                } else {
                    return Ok(None);
                }
            }
            (None, Some(a)) => {
                if a.cursor < a.samples.len() {
                    false
                } else {
                    return Ok(None);
                }
            }
            (None, None) => return Ok(None),
        };

        if next_is_video {
            self.read_next_video()
        } else {
            self.read_next_audio()
        }
    }

    fn read_next_video(&mut self) -> Mp4AdapterResult<Option<MediaFrame>> {
        let Some(ref mut v) = self.video else {
            return Ok(None);
        };
        let sample = v.samples[v.cursor];
        v.cursor += 1;

        self.reader.seek(SeekFrom::Start(sample.file_offset))?;
        let mut buf = BytesMut::zeroed(sample.size as usize);
        self.reader.read_exact(&mut buf)?;
        let raw = buf.freeze();

        let len_bytes = v.nalu_len_size.unwrap_or(4);
        let unit = codec_common::video::reader::parse_nal_units_zero_copy(
            raw,
            v.codec,
            NaluPackaging::LengthPrefixed { len_bytes },
        )?;

        let dts_ns = u64::try_from(sample.dts_ns).unwrap_or(0);
        let pts_ns = u64::try_from(sample.pts_ns).unwrap_or(dts_ns);

        let updated_cfg = if v.inband_parameter_sets {
            match &unit {
                VideoFrameUnit::H264 { nal_units } => extract_inband_h264_config(nal_units),
                VideoFrameUnit::Hevc { nal_units } => extract_inband_hevc_config(nal_units),
                _ => None,
            }
        } else {
            None
        };

        let frame_type = if sample.is_sync || unit.has_idr() {
            FrameType::KeyFrame
        } else {
            FrameType::CodedFrames
        };
        let frame_info = VideoFrameInfo::new(
            v.codec,
            frame_type,
            MediaFrameTimestamp::new(pts_ns, dts_ns),
        );
        let video_frame = MediaFrame::Video {
            frame_info,
            payload: unit,
        };

        if let Some(new_cfg) = updated_cfg
            && !v.config.same_decoder_config(&new_cfg)
        {
            v.config = new_cfg.clone();
            self.queued.push_back(video_frame);
            return Ok(Some(MediaFrame::VideoConfig {
                timestamp_nano: dts_ns,
                config: Box::new(new_cfg),
                layer_id: None,
            }));
        }

        Ok(Some(video_frame))
    }

    fn read_next_audio(&mut self) -> Mp4AdapterResult<Option<MediaFrame>> {
        let Some(ref mut a) = self.audio else {
            return Ok(None);
        };
        let sample = a.samples[a.cursor];
        a.cursor += 1;

        self.reader.seek(SeekFrom::Start(sample.file_offset))?;
        let mut buf = BytesMut::zeroed(sample.size as usize);
        self.reader.read_exact(&mut buf)?;
        let raw = buf.freeze();

        let dts_ns = u64::try_from(sample.dts_ns).unwrap_or(0);
        let frame_info = AudioFrameInfo::new(
            a.codec,
            FrameType::CodedFrames,
            a.format.sample_rate,
            a.format.sample_format,
            a.format.channels,
            dts_ns,
        );
        Ok(Some(MediaFrame::Audio {
            frame_info,
            payload: raw,
        }))
    }
}

fn read_box_payload<R: Read>(
    reader: &mut R,
    box_type: FourCC,
    payload_len: u64,
) -> Mp4AdapterResult<bytes::Bytes> {
    let len = usize::try_from(payload_len).map_err(|_| {
        Mp4AdapterError::InvalidSampleTable(format!("box {box_type} too large to load in memory"))
    })?;
    let mut buf = BytesMut::zeroed(len);
    reader.read_exact(&mut buf)?;
    Ok(buf.freeze())
}

fn select_track<'a>(
    tracks: &'a [TrackBox],
    desired_handler: HandlerType,
    explicit_id: Option<u32>,
    label: &'static str,
) -> Mp4AdapterResult<Option<(&'a TrackBox, DecodedTrackConfig)>> {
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
        let first_entry = trak.mdia.minf.stbl.stsd.entries.first().ok_or_else(|| {
            Mp4AdapterError::InvalidSampleTable(format!("track {id} has empty stsd"))
        })?;
        let decoded = decode_sample_entry(first_entry)?;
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
            let Some(first_entry) = trak.mdia.minf.stbl.stsd.entries.first() else {
                continue;
            };
            match decode_sample_entry(first_entry) {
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

fn compute_duration_ns(
    moov: &MovieBox,
    video: Option<&[IndexedSample]>,
    audio: Option<&[IndexedSample]>,
) -> u64 {
    let mut max_end_ns = u_ticks_to_ns(moov.mvhd.duration, moov.mvhd.timescale);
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
