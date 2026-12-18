//! Indexed file input and the public demux configuration shared with streaming readers.
use std::{
    collections::VecDeque,
    io::{Read, Seek, SeekFrom},
};

use bytes::{Bytes, BytesMut};
use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use media_core::{MediaFrame, sample::SampleSource};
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
pub(crate) use tracks::{DemuxTracks, PendingFragment, SampleTrace};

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
    declared_duration: bool,
}

/// Complete top-level box in a seekable recording. All offsets are absolute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mp4BoxLocation {
    pub box_type: FourCC,
    pub start: u64,
    pub payload_start: u64,
    pub end: u64,
}

/// One delivered frame and indices into the recording's top-level box list.
/// Metadata is synthesized and deliberately carries no encoded sample.
#[derive(Debug, Clone)]
pub struct Mp4DemuxFrame {
    pub frame: MediaFrame,
    pub source: Option<SampleSource>,
    pub init_box: usize,
    pub media_box: Option<usize>,
    pub fragment_box: Option<usize>,
}

/// Seekable ISO BMFF / MP4 & fMP4 demuxer emitting DTS-interleaved [`MediaFrame`]s.
pub struct Mp4Demuxer<R> {
    reader: R,
    file_len: u64,
    file_info: Mp4FileInfo,
    boxes: Vec<Mp4BoxLocation>,
    init_box: usize,
    startup_frames: Vec<Mp4DemuxFrame>,
    queued: VecDeque<Mp4DemuxFrame>,
    initial_info: Mp4FileInfo,
    initial_tracks: DemuxTracks,
    tracks: DemuxTracks,
    video_samples: Vec<IndexedSample>,
    video_cursor: usize,
    audio_samples: Vec<IndexedSample>,
    audio_cursor: usize,
    fragment_cursor: usize,
    current_fragment: Option<usize>,
    pending_frag_samples: VecDeque<FragmentSample>,
}

impl<R: Read + Seek> Mp4Demuxer<R> {
    pub fn open(mut reader: R, config: Mp4DemuxConfig) -> Mp4AdapterResult<Self> {
        let file_len = reader.seek(SeekFrom::End(0))?;
        reader.seek(SeekFrom::Start(0))?;

        let mut ftyp: Option<FileTypeBox> = None;
        let mut moov = None;
        let mut boxes = Vec::new();
        let mut init_box = 0;
        let mut has_fragments = false;
        while let Some(header) = BoxHeader::read_from_reader(&mut reader)? {
            let cur_pos = reader.stream_position()?;
            let payload_len = header
                .payload_size
                .unwrap_or_else(|| file_len.saturating_sub(cur_pos));
            let end = cur_pos
                .checked_add(payload_len)
                .filter(|end| *end <= file_len)
                .ok_or_else(|| {
                    Mp4AdapterError::InvalidSampleTable(format!(
                        "truncated {} box at {}",
                        header.box_type,
                        cur_pos - header.header_size
                    ))
                })?;
            // Bound header-only expansion, including files consisting entirely of empty boxes.
            if boxes.len() >= 1_048_576 {
                return Err(Mp4AdapterError::InvalidSampleTable(
                    "too many top-level MP4 boxes".into(),
                ));
            }
            has_fragments |= header.box_type == FourCC::MOOF;
            boxes.push(Mp4BoxLocation {
                box_type: header.box_type,
                start: cur_pos - header.header_size,
                payload_start: cur_pos,
                end,
            });
            if (header.box_type == FourCC::FTYP || header.box_type == FourCC::STYP)
                && ftyp.is_none()
            {
                let bytes = read_box_payload(&mut reader, header.box_type, payload_len)?;
                ftyp = Some(FileTypeBox::decode_exact(bytes)?);
            } else if header.box_type == FourCC::MOOV && moov.is_none() {
                let bytes = read_box_payload(&mut reader, header.box_type, payload_len)?;
                init_box = boxes.len() - 1;
                moov = Some((
                    MovieBox::decode_exact(bytes.clone())?,
                    bytes,
                    header.header_size,
                ));
            } else {
                reader.seek(SeekFrom::Start(end))?;
            }
            if header.payload_size.is_none() {
                break;
            }
        }

        let (moov, payload, header_size) = moov.ok_or(Mp4AdapterError::MissingMoov)?;
        let IndexedTracks {
            mut tracks,
            file_info,
            startup_frames,
            video_samples,
            audio_samples,
        } = DemuxTracks::open_file(
            &moov,
            &config,
            ftyp.map(|f| f.major_brand.to_string()),
            moov.has_mvex() || has_fragments,
            file_len,
        )?;
        tracks.bind_records(&moov, &payload, header_size);
        let startup_frames: Vec<_> = startup_frames
            .into_iter()
            .zip(tracks.startup_sources())
            .map(|(frame, source)| Mp4DemuxFrame {
                frame,
                source,
                init_box,
                media_box: None,
                fragment_box: None,
            })
            .collect();
        let queued = VecDeque::from(startup_frames.clone());

        Ok(Self {
            reader,
            file_len,
            init_box,
            boxes,
            initial_info: file_info.clone(),
            file_info,
            startup_frames,
            queued,
            initial_tracks: tracks.clone(),
            tracks,
            video_samples,
            video_cursor: 0,
            audio_samples,
            audio_cursor: 0,
            fragment_cursor: 0,
            current_fragment: None,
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
        self.fragment_cursor = 0;
        self.current_fragment = None;
        self.file_info = self.initial_info.clone();
        self.pending_frag_samples.clear();
        self.queued = VecDeque::from(self.startup_frames.clone());
        Ok(())
    }

    /// Read the next [`MediaFrame`] in DTS-interleaved order, or `Ok(None)` at EOF.
    pub fn next_frame(&mut self) -> Mp4AdapterResult<Option<MediaFrame>> {
        Ok(self.next_frame_with_source()?.map(|f| f.frame))
    }

    pub fn boxes(&self) -> &[Mp4BoxLocation] {
        &self.boxes
    }

    pub fn next_frame_with_source(&mut self) -> Mp4AdapterResult<Option<Mp4DemuxFrame>> {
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
        while let Some(loc) = self.boxes.get(self.fragment_cursor) {
            let index = self.fragment_cursor;
            self.fragment_cursor += 1;
            if loc.box_type != FourCC::MOOF {
                continue;
            }
            self.reader.seek(SeekFrom::Start(loc.payload_start))?;
            let bytes =
                read_box_payload(&mut self.reader, FourCC::MOOF, loc.end - loc.payload_start)?;
            crate::fragment::precheck_moof_sample_limit(
                &bytes,
                crate::fragment::MAX_FILE_FRAGMENT_SAMPLES,
            )?;
            let moof = MovieFragmentBox::decode_exact(bytes)?;
            let pending = self.tracks.prepare_fragment(&moof, loc.start)?;
            self.tracks = pending.tracks;
            if !pending.samples.is_empty() {
                self.current_fragment = Some(index);
                self.pending_frag_samples.extend(pending.samples);
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn read_sample(&mut self, fs: FragmentSample) -> Mp4AdapterResult<Option<Mp4DemuxFrame>> {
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

        let media_box = self
            .boxes
            .partition_point(|b| b.end <= fs.sample.file_offset);
        let loc = self
            .boxes
            .get(media_box)
            .filter(|b| {
                b.box_type == FourCC::MDAT
                    && b.payload_start <= fs.sample.file_offset
                    && end <= b.end
            })
            .ok_or_else(|| {
                Mp4AdapterError::InvalidSampleTable(format!(
                    "sample range [{}, {end}) outside mdat payload",
                    fs.sample.file_offset
                ))
            })?;
        if u64::from(fs.sample.size) > MAX_IN_MEMORY_BOX_BYTES {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "sample exceeds memory budget".into(),
            ));
        }
        self.reader.seek(SeekFrom::Start(fs.sample.file_offset))?;
        let mut buf = BytesMut::zeroed(fs.sample.size as usize);
        self.reader.read_exact(&mut buf)?;
        let raw = buf.freeze();

        let (config, frame) = self.tracks.decode_sample(fs, raw)?;
        if self.current_fragment.is_some() {
            self.tracks.record_sample(&mut self.file_info, fs);
        }
        let (config_source, source) = self.tracks.sources(fs, loc.start);
        let located = |frame, source| Mp4DemuxFrame {
            frame,
            source,
            init_box: self.init_box,
            fragment_box: self.current_fragment,
            media_box: Some(media_box),
        };
        let frame = located(frame, Some(source));
        if let Some(config) = config {
            self.queued.push_back(frame);
            return Ok(Some(located(config, config_source)));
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
