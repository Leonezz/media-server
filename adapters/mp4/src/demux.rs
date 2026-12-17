//! Indexed file input and the public demux configuration shared with streaming readers.
use std::{
    collections::VecDeque,
    io::{Read, Seek, SeekFrom},
};

use bytes::{Bytes, BytesMut};
use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use media_core::MediaFrame;
use mp4_formats::{
    boxes::{FileTypeBox, MovieBox, MovieFragmentBox},
    fourcc::FourCC,
    header::BoxHeader,
};
use wire_codec::WireDecode;

use crate::{
    errors::{Mp4AdapterError, Mp4AdapterResult},
    fragment::{FragmentSample, FragmentTrackKind},
    timeline::IndexedSample,
};

mod tracks;
use tracks::IndexedTracks;
pub(crate) use tracks::{DemuxTracks, PendingFragment};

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

/// Seekable ISO BMFF / MP4 & fMP4 demuxer emitting DTS-interleaved [`MediaFrame`]s.
pub struct Mp4Demuxer<R> {
    reader: R,
    file_len: u64,
    file_info: Mp4FileInfo,
    startup_frames: Vec<MediaFrame>,
    queued: VecDeque<MediaFrame>,
    initial_tracks: DemuxTracks,
    tracks: DemuxTracks,
    video_samples: Vec<IndexedSample>,
    video_cursor: usize,
    audio_samples: Vec<IndexedSample>,
    audio_cursor: usize,
    fragment_start_pos: u64,
    fragment_cursor_pos: u64,
    pending_frag_samples: VecDeque<FragmentSample>,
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
        let IndexedTracks {
            tracks,
            file_info,
            startup_frames,
            video_samples,
            audio_samples,
        } = DemuxTracks::open_file(
            &moov,
            &config,
            ftyp.map(|f| f.major_brand.to_string()),
            moov.has_mvex() || first_moof_offset.is_some(),
            file_len,
        )?;
        let fragment_start_pos = first_moof_offset.unwrap_or(file_len);
        let queued = VecDeque::from(startup_frames.clone());

        Ok(Self {
            reader,
            file_len,
            file_info,
            startup_frames,
            queued,
            initial_tracks: tracks.clone(),
            tracks,
            video_samples,
            video_cursor: 0,
            audio_samples,
            audio_cursor: 0,
            fragment_start_pos,
            fragment_cursor_pos: fragment_start_pos,
            pending_frag_samples: VecDeque::new(),
        })
    }

    pub fn file_info(&self) -> &Mp4FileInfo {
        &self.file_info
    }

    /// Reset all track and fragment cursors and re-queue initial `Metadata`/`VideoConfig`/`AudioConfig` frames.
    pub fn rewind(&mut self) -> Mp4AdapterResult<()> {
        self.video_cursor = 0;
        self.audio_cursor = 0;
        self.tracks = self.initial_tracks.clone();
        self.fragment_cursor_pos = self.fragment_start_pos;
        self.pending_frag_samples.clear();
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
            let (kind, sample) = if is_video {
                let sample = self.video_samples[self.video_cursor];
                self.video_cursor += 1;
                (FragmentTrackKind::Video, sample)
            } else {
                let sample = self.audio_samples[self.audio_cursor];
                self.audio_cursor += 1;
                (FragmentTrackKind::Audio, sample)
            };
            return self.read_sample(FragmentSample {
                kind,
                sample,
                flags_explicit: true,
            });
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
        self.read_sample(fs)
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
                let pending = self.tracks.prepare_fragment(&moof, box_start)?;
                // Seekable readers deliver one accepted sample at a time and
                // can reference payloads across multiple mdat boxes.
                self.tracks = pending.tracks;
                if pending.samples.is_empty() {
                    continue;
                }
                self.pending_frag_samples.extend(pending.samples);
                return Ok(true);
            }

            self.fragment_cursor_pos = next_pos;
            if header.payload_size.is_none() {
                break;
            }
        }
        Ok(false)
    }

    fn read_sample(&mut self, fs: FragmentSample) -> Mp4AdapterResult<Option<MediaFrame>> {
        let end = fs
            .sample
            .file_offset
            .checked_add(u64::from(fs.sample.size))
            .ok_or_else(|| Mp4AdapterError::InvalidFragment("sample offset overflow".into()))?;
        if end > self.file_len {
            let track_id = self.tracks.track_id(fs.kind);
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

        let (config, frame) = self.tracks.decode_sample(fs, raw)?;
        if let Some(config) = config {
            self.queued.push_back(frame);
            return Ok(Some(config));
        }
        Ok(Some(frame))
    }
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
