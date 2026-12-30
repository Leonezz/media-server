mod indexed;

use indexed::ForwardSamples;
use std::{
    collections::VecDeque,
    io::{self, Read},
};

use bytes::Bytes;
use media_core::MediaFrame;
use mp4_formats::{
    boxes::{FileTypeBox, MovieBox},
    fourcc::FourCC,
    header::BoxHeader,
};
use wire_codec::WireDecode;

use crate::{
    demux::{
        DemuxTracks, FileProfile, IndexedTracks, MAX_IN_MEMORY_BOX_BYTES, Mp4DemuxConfig,
        Mp4FileInfo, PendingFragment, discard_box_payload, read_bounded_to_end, read_box_payload,
    },
    errors::{Mp4AdapterError, Mp4AdapterResult},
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

fn read_movie(reader: &mut impl Read, header: BoxHeader) -> Mp4AdapterResult<(MovieBox, Bytes)> {
    let len = header
        .payload_size
        .ok_or_else(|| Mp4AdapterError::InvalidFragment("open-ended moov in stream".into()))?;
    let bytes = read_box_payload(reader, FourCC::MOOV, len)?;
    Ok((MovieBox::decode_exact(bytes.clone())?, bytes))
}

/// Sequential fMP4 / CMAF or fast-start MP4 demuxer for non-seekable input.
pub struct Fmp4StreamDemuxer<R> {
    reader: CountingReader<R>,
    config: Mp4DemuxConfig,
    profile: FileProfile,
    file_info: Mp4FileInfo,
    diagnostics: crate::demux::DemuxDiagnostics,
    queued: VecDeque<MediaFrame>,
    tracks: DemuxTracks,
    indexed: Option<ForwardSamples>,
    eof_reached: bool,
}

impl<R: Read> Fmp4StreamDemuxer<R> {
    pub fn open(inner: R, config: Mp4DemuxConfig) -> Mp4AdapterResult<Self> {
        let mut reader = CountingReader::new(inner);
        let mut profile = None;
        let mut initialization = None;

        while let Some(header) = BoxHeader::read_from_reader(&mut reader)? {
            if header.box_type == FourCC::FTYP || header.box_type == FourCC::STYP {
                let len = header.payload_size.ok_or_else(|| {
                    Mp4AdapterError::InvalidFragment("open-ended ftyp/styp in stream".into())
                })?;
                let bytes = read_box_payload(&mut reader, header.box_type, len)?;
                if profile.is_none() || header.box_type == FourCC::FTYP {
                    profile = Some(FileProfile::new(
                        header.box_type,
                        &FileTypeBox::decode_exact(bytes)?,
                    ));
                }
            } else if header.box_type == FourCC::MOOV {
                initialization = Some(header);
                break;
            } else if header.box_type == FourCC::MOOF {
                return Err(Mp4AdapterError::MissingMoov);
            } else if header.box_type == FourCC::MDAT {
                return Err(Mp4AdapterError::SeekRequired {
                    layout: "media_before_moov",
                });
            } else {
                let is_open_ended = header.payload_size.is_none();
                discard_box_payload(&mut reader, header.payload_size)?;
                if is_open_ended {
                    break;
                }
            }
        }

        let header = initialization.ok_or(Mp4AdapterError::MissingMoov)?;
        let profile = profile.unwrap_or_default();
        let start = reader.position() - header.header_size;
        let (moov, bytes) = read_movie(&mut reader, header)?;
        // mvex announces fragments even when no moof has arrived yet. Empty
        // sample tables alone do not turn a flat movie into a live source.
        let (mut tracks, file_info, startup_frames, indexed) = if moov.has_mvex() {
            let (tracks, info, frames) = DemuxTracks::open_stream(&moov, &config, profile)?;
            (tracks, info, frames, None)
        } else {
            let IndexedTracks {
                tracks,
                file_info,
                startup_frames,
                video_samples,
                audio_samples,
            } = DemuxTracks::open_indexed(&moov, &config, profile, false, None, |_, _| Ok(None))?;
            let indexed = ForwardSamples::new(video_samples, audio_samples, reader.position())?;
            (tracks, file_info, startup_frames, Some(indexed))
        };
        tracks.bind_records(&moov, &bytes, start, header.header_size);
        let mut diagnostics = crate::demux::DemuxDiagnostics::default();
        diagnostics.init(&file_info);

        Ok(Self {
            reader,
            config,
            profile,
            file_info,
            diagnostics,
            queued: VecDeque::from(startup_frames),
            tracks,
            indexed,
            eof_reached: false,
        })
    }

    pub fn file_info(&self) -> &Mp4FileInfo {
        &self.file_info
    }

    /// Drain newly committed warnings without changing the file summary.
    pub fn take_diagnostics(&mut self) -> yams_diagnostics::DiagnosticSamples {
        self.diagnostics.take()
    }

    pub fn bytes_read(&self) -> u64 {
        self.reader.position()
    }

    /// Read the next sample in decode order, or `Ok(None)` at EOF.
    pub fn next_frame(&mut self) -> Mp4AdapterResult<Option<MediaFrame>> {
        let frame = self
            .read_next()
            .inspect_err(|_| self.tracks.invalidate_av2())?;
        if frame.is_none() {
            self.file_info.check_av2_media()?;
        }
        Ok(frame)
    }

    fn read_next(&mut self) -> Mp4AdapterResult<Option<MediaFrame>> {
        if let Some(frame) = self.queued.pop_front() {
            return Ok(Some(frame));
        }
        if self.eof_reached {
            return Ok(None);
        }

        if let Some(indexed) = self.indexed.as_mut() {
            while let Some((sample, bytes)) = indexed.next(&mut self.reader)? {
                let (config, frames) = self.tracks.decode_sample(sample, bytes, None, false)?;
                self.tracks
                    .confirm_audio_info(&mut self.file_info, sample, &mut self.diagnostics);
                self.queued.extend(config);
                self.queued.extend(frames);
                if let Some(frame) = self.queued.pop_front() {
                    return Ok(Some(frame));
                }
            }
            // Validate the tail, including byte ranges of unselected tracks.
            while let Some(header) = BoxHeader::read_from_reader(&mut self.reader)? {
                if matches!(header.box_type, FourCC::MOOF | FourCC::MOOV) {
                    return Err(Mp4AdapterError::SeekRequired {
                        layout: "hybrid_movie",
                    });
                }
                discard_box_payload(&mut self.reader, header.payload_size)?;
            }
            self.eof_reached = true;
            return Ok(None);
        }

        loop {
            let box_start = self.reader.position();
            let Some(header) = BoxHeader::read_from_reader(&mut self.reader)? else {
                self.eof_reached = true;
                return Ok(None);
            };

            if header.box_type == FourCC::FTYP {
                let len = header.payload_size.ok_or_else(|| {
                    Mp4AdapterError::InvalidFragment("open-ended ftyp in stream".into())
                })?;
                let bytes = read_box_payload(&mut self.reader, FourCC::FTYP, len)?;
                self.profile = FileProfile::new(FourCC::FTYP, &FileTypeBox::decode_exact(bytes)?);
            } else if header.box_type == FourCC::MOOV {
                self.file_info.check_av2_media()?;
                // Bind the replacement's records before publishing any track state.
                let (moov, bytes) = read_movie(&mut self.reader, header)?;
                let (mut tracks, info, frames) =
                    DemuxTracks::open_stream(&moov, &self.config, self.profile)?;
                tracks.bind_records(&moov, &bytes, box_start, header.header_size);
                self.tracks = tracks;
                self.diagnostics.init(&info);
                self.file_info = info;
                self.queued = frames.into();
            } else if header.box_type == FourCC::MOOF {
                let len = header.payload_size.ok_or_else(|| {
                    Mp4AdapterError::InvalidFragment("open-ended moof box in stream".into())
                })?;
                let bytes = read_box_payload(&mut self.reader, FourCC::MOOF, len)?;
                let moof = crate::fragment::decode_moof(
                    bytes,
                    crate::fragment::MAX_FILE_FRAGMENT_SAMPLES,
                )?;
                let pending = self.tracks.prepare_fragment(
                    &moof,
                    box_start,
                    &mut self.file_info,
                    &mut self.diagnostics,
                )?;
                if !pending.has_payload() {
                    self.tracks = pending.finish_empty();
                    continue;
                }
                self.consume_fragment_mdat(pending)?;
            } else {
                let is_open_ended = header.payload_size.is_none();
                discard_box_payload(&mut self.reader, header.payload_size)?;
                if is_open_ended {
                    self.eof_reached = true;
                    return Ok(None);
                }
            }
            if let Some(frame) = self.queued.pop_front() {
                return Ok(Some(frame));
            }
        }
    }

    fn consume_fragment_mdat(&mut self, pending: PendingFragment) -> Mp4AdapterResult<()> {
        loop {
            let offset = self.reader.position();
            let Some(header) = BoxHeader::read_from_reader(&mut self.reader)? else {
                return Err(Mp4AdapterError::TruncatedFragment { offset });
            };

            if header.box_type == FourCC::MDAT {
                let payload_start = self.reader.position();
                let mdat_bytes: Bytes = match header.payload_size {
                    Some(sz) => read_box_payload(&mut self.reader, FourCC::MDAT, sz)?,
                    None => {
                        let bytes = read_bounded_to_end(
                            &mut self.reader,
                            FourCC::MDAT,
                            MAX_IN_MEMORY_BOX_BYTES,
                        )?;
                        self.eof_reached = true;
                        bytes
                    }
                };
                let mut frames = Vec::new();
                self.tracks = pending.decode_mdat(
                    payload_start,
                    mdat_bytes,
                    &mut frames,
                    &mut self.file_info,
                    &mut self.diagnostics,
                    None,
                )?;
                self.queued = frames.into();
                return Ok(());
            } else if matches!(header.box_type, FourCC::MOOF | FourCC::MOOV | FourCC::FTYP) {
                return Err(Mp4AdapterError::TruncatedFragment { offset });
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn box_reads_resume_after_interruption_without_crossing_the_record() {
        struct Choppy(bool, Cursor<Vec<u8>>);
        impl Read for Choppy {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.0 = !self.0;
                if self.0 {
                    Err(io::ErrorKind::Interrupted.into())
                } else {
                    let len = buf.len().min(1);
                    self.1.read(&mut buf[..len])
                }
            }
        }
        let mut reader = Choppy(false, Cursor::new(vec![1, 2, 3, 4, 5]));
        assert_eq!(
            read_box_payload(&mut reader, FourCC::MOOF, 2)
                .unwrap()
                .as_ref(),
            [1, 2]
        );
        assert_eq!(
            read_bounded_to_end(&mut reader, FourCC::MDAT, 3)
                .unwrap()
                .as_ref(),
            [3, 4, 5]
        );
    }

    #[test]
    fn read_box_payload_rejects_short_eof_without_giant_preallocation() {
        let mut reader = Cursor::new(Vec::<u8>::new());
        let err = read_box_payload(&mut reader, FourCC::MOOF, 500 * 1024 * 1024).unwrap_err();
        assert!(matches!(err, Mp4AdapterError::Io(e) if e.kind() == io::ErrorKind::UnexpectedEof));
    }

    #[test]
    fn read_bounded_to_end_rejects_oversized_open_ended_mdat() {
        let mut reader = Cursor::new(vec![0u8; 64]);
        let err = read_bounded_to_end(&mut reader, FourCC::MDAT, 32).unwrap_err();
        assert!(matches!(err, Mp4AdapterError::InvalidFragment(_)));
        assert_eq!(reader.position(), 33);
        let mut ok_reader = Cursor::new(vec![7u8; 32]);
        let ok = read_bounded_to_end(&mut ok_reader, FourCC::MDAT, 32).unwrap();
        assert_eq!(ok.len(), 32);
    }
}
