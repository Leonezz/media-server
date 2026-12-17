use std::{
    collections::VecDeque,
    io::{self, Read},
};

use bytes::Bytes;
use media_core::MediaFrame;
use mp4_formats::{
    boxes::{FileTypeBox, MovieBox, MovieFragmentBox, TrackExtendsBox},
    fourcc::FourCC,
    header::BoxHeader,
};
use wire_codec::WireDecode;

use crate::{
    demux::{
        ActiveAudioState, ActiveVideoState, Mp4DemuxConfig, Mp4FileInfo, build_audio_frame,
        build_startup_frames, build_video_frame, compute_duration_ns, discard_box_payload,
        init_selected_tracks, read_box_payload,
    },
    errors::{Mp4AdapterError, Mp4AdapterResult},
    fragment::{FragmentSample, FragmentTrackKind, resolve_moof_samples},
};

struct CountingReader<R> {
    inner: R,
    pos: u64,
}

impl<R: Read> CountingReader<R> {
    fn new(inner: R) -> Self {
        Self { inner, pos: 0 }
    }

    #[inline]
    fn position(&self) -> u64 {
        self.pos
    }
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.pos += n as u64;
        Ok(n)
    }
}

/// Non-seekable sequential fMP4 / CMAF stream demuxer (`R: Read`, supports stdin pipes).
pub struct Fmp4StreamDemuxer<R> {
    reader: CountingReader<R>,
    file_info: Mp4FileInfo,
    queued: VecDeque<MediaFrame>,
    video: Option<ActiveVideoState>,
    audio: Option<ActiveAudioState>,
    all_trex: Vec<TrackExtendsBox>,
    timeline_shift_ns: Option<i128>,
    eof_reached: bool,
}

impl<R: Read> Fmp4StreamDemuxer<R> {
    pub fn open(inner: R, config: Mp4DemuxConfig) -> Mp4AdapterResult<Self> {
        let mut reader = CountingReader::new(inner);
        let mut ftyp: Option<FileTypeBox> = None;
        let mut moov: Option<MovieBox> = None;

        while let Some(header) = BoxHeader::read_from_reader(&mut reader)? {
            if header.box_type == FourCC::FTYP || header.box_type == FourCC::STYP {
                let len = header.payload_size.ok_or_else(|| {
                    Mp4AdapterError::InvalidFragment("open-ended ftyp/styp in stream".into())
                })?;
                let bytes = read_box_payload(&mut reader, header.box_type, len)?;
                if ftyp.is_none() {
                    ftyp = Some(FileTypeBox::decode_exact(bytes)?);
                }
            } else if header.box_type == FourCC::MOOV {
                let len = header.payload_size.ok_or_else(|| {
                    Mp4AdapterError::InvalidFragment("open-ended moov in stream".into())
                })?;
                let bytes = read_box_payload(&mut reader, FourCC::MOOV, len)?;
                moov = Some(MovieBox::decode_exact(bytes)?);
                break;
            } else if header.box_type == FourCC::MOOF {
                return Err(Mp4AdapterError::InvalidFragment(
                    "encountered moof before initialization moov in stream".into(),
                ));
            } else if header.box_type == FourCC::MDAT {
                return Err(Mp4AdapterError::InvalidFragment(
                    "non-seekable stdin/stream cannot read mdat before moov (re-mux with -movflags empty_moov+frag_keyframe)".into(),
                ));
            } else {
                let is_open_ended = header.payload_size.is_none();
                discard_box_payload(&mut reader, header.payload_size)?;
                if is_open_ended {
                    break;
                }
            }
        }

        let moov = moov.ok_or(Mp4AdapterError::MissingMoov)?;
        let has_nonempty_stbl = moov
            .tracks
            .iter()
            .any(|t| t.mdia.minf.stbl.stsz.sample_count() > 0);
        if has_nonempty_stbl && !moov.has_mvex() {
            return Err(Mp4AdapterError::InvalidFragment(
                "non-fragmented MP4 with sample tables requires seekable file input, not non-seekable stdin".into(),
            ));
        }

        let (video_state, audio_state) = init_selected_tracks(&moov, &config)?;
        let duration_ns = compute_duration_ns(&moov, None, None);
        let startup_frames = build_startup_frames(
            video_state.as_ref(),
            audio_state.as_ref(),
            None,
            (duration_ns > 0).then_some(duration_ns as f64 / 1_000_000_000.0),
        );

        let file_info = Mp4FileInfo {
            major_brand: ftyp.map(|f| f.major_brand.to_string()),
            duration_ns,
            is_fragmented: true,
            video_track_id: video_state.as_ref().map(|v| v.track_id),
            video_codec: video_state.as_ref().map(|v| v.codec),
            width: video_state.as_ref().and_then(|v| v.width),
            height: video_state.as_ref().and_then(|v| v.height),
            audio_track_id: audio_state.as_ref().map(|a| a.track_id),
            audio_codec: audio_state.as_ref().map(|a| a.codec),
            sample_rate: audio_state.as_ref().map(|a| a.format.sample_rate.as_hz()),
            channels: audio_state.as_ref().map(|a| a.format.channels.count()),
            total_video_samples: 0,
            total_audio_samples: 0,
            has_b_frames: false,
        };

        let all_trex = moov
            .mvex
            .as_ref()
            .map(|m| m.trexs.clone())
            .unwrap_or_default();

        Ok(Self {
            reader,
            file_info,
            queued: VecDeque::from(startup_frames),
            video: video_state,
            audio: audio_state,
            all_trex,
            timeline_shift_ns: None,
            eof_reached: false,
        })
    }

    pub fn file_info(&self) -> &Mp4FileInfo {
        &self.file_info
    }

    pub fn bytes_read(&self) -> u64 {
        self.reader.position()
    }

    /// Read the next [`MediaFrame`] from incoming `(moof, mdat)` fragments, or `Ok(None)` at EOF.
    pub fn next_frame(&mut self) -> Mp4AdapterResult<Option<MediaFrame>> {
        if let Some(frame) = self.queued.pop_front() {
            return Ok(Some(frame));
        }
        if self.eof_reached {
            return Ok(None);
        }

        loop {
            let box_start = self.reader.position();
            let Some(header) = BoxHeader::read_from_reader(&mut self.reader)? else {
                self.eof_reached = true;
                return Ok(None);
            };

            if header.box_type == FourCC::MOOF {
                let len = header.payload_size.ok_or_else(|| {
                    Mp4AdapterError::InvalidFragment("open-ended moof box in stream".into())
                })?;
                let bytes = read_box_payload(&mut self.reader, FourCC::MOOF, len)?;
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
                self.consume_fragment_mdat(&mut resolved)?;
                if let Some(frame) = self.queued.pop_front() {
                    return Ok(Some(frame));
                }
            } else {
                let is_open_ended = header.payload_size.is_none();
                discard_box_payload(&mut self.reader, header.payload_size)?;
                if is_open_ended {
                    self.eof_reached = true;
                    return Ok(None);
                }
            }
        }
    }

    fn consume_fragment_mdat(&mut self, samples: &mut [FragmentSample]) -> Mp4AdapterResult<()> {
        loop {
            let Some(header) = BoxHeader::read_from_reader(&mut self.reader)? else {
                return Err(Mp4AdapterError::InvalidFragment(
                    "unexpected EOF waiting for fragment mdat".into(),
                ));
            };

            if header.box_type == FourCC::MDAT {
                let payload_start = self.reader.position();
                let mdat_bytes: Bytes = match header.payload_size {
                    Some(sz) => read_box_payload(&mut self.reader, FourCC::MDAT, sz)?,
                    None => {
                        let mut rest = Vec::new();
                        self.reader.read_to_end(&mut rest)?;
                        self.eof_reached = true;
                        Bytes::from(rest)
                    }
                };
                let payload_end = payload_start + mdat_bytes.len() as u64;

                let shift = *self.timeline_shift_ns.get_or_insert_with(|| {
                    let min_ts = samples
                        .iter()
                        .map(|s| s.sample.dts_ns.min(s.sample.pts_ns))
                        .min()
                        .unwrap_or(0);
                    if min_ts < 0 { -min_ts } else { 0 }
                });
                if shift != 0 {
                    for s in samples.iter_mut() {
                        s.sample.dts_ns += shift;
                        s.sample.pts_ns += shift;
                    }
                }

                for &fs in samples.iter() {
                    let end = fs
                        .sample
                        .file_offset
                        .checked_add(u64::from(fs.sample.size))
                        .ok_or_else(|| {
                            Mp4AdapterError::InvalidFragment("offset overflow".into())
                        })?;
                    if fs.sample.file_offset < payload_start || end > payload_end {
                        return Err(Mp4AdapterError::InvalidFragment(format!(
                            "fragment sample range [{}, {}) outside mdat [{}, {})",
                            fs.sample.file_offset, end, payload_start, payload_end
                        )));
                    }
                    let rel = (fs.sample.file_offset - payload_start) as usize;
                    let raw = mdat_bytes.slice(rel..rel + fs.sample.size as usize);

                    match fs.kind {
                        FragmentTrackKind::Video => {
                            let v = self.video.as_mut().expect("video state exists");
                            let (cfg_opt, frame) =
                                build_video_frame(v, raw, fs.sample, fs.flags_explicit)?;
                            if let Some(cfg) = cfg_opt {
                                self.queued.push_back(cfg);
                            }
                            self.queued.push_back(frame);
                        }
                        FragmentTrackKind::Audio => {
                            let a = self.audio.as_mut().expect("audio state exists");
                            let (cfg_opt, frame) = build_audio_frame(a, raw, fs.sample)?;
                            if let Some(cfg) = cfg_opt {
                                self.queued.push_back(cfg);
                            }
                            self.queued.push_back(frame);
                        }
                    }
                }
                return Ok(());
            } else if header.box_type == FourCC::MOOF {
                return Err(Mp4AdapterError::InvalidFragment(
                    "encountered next moof before mdat for previous fragment".into(),
                ));
            } else {
                let is_open_ended = header.payload_size.is_none();
                discard_box_payload(&mut self.reader, header.payload_size)?;
                if is_open_ended {
                    return Err(Mp4AdapterError::InvalidFragment(
                        "unexpected open-ended box before fragment mdat".into(),
                    ));
                }
            }
        }
    }
}
