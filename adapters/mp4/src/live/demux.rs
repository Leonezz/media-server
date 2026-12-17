use bytes::{Bytes, BytesMut};

use media_core::MediaFrame;
use mp4_formats::{
    boxes::{FileTypeBox, MovieBox, MovieFragmentBox, TrackExtendsBox},
    fourcc::FourCC,
    header::BoxHeader,
};
use wire_codec::{ByteReader, WireDecode};

use crate::{
    demux::{
        ActiveAudioState, ActiveVideoState, Mp4DemuxConfig, Mp4FileInfo, build_audio_frame,
        build_startup_frames, build_video_frame, compute_duration_ns, init_selected_tracks,
    },
    errors::{Mp4AdapterError, Mp4AdapterResult},
    fragment::{FragmentSample, FragmentTrackKind, resolve_moof_samples},
};

const DEFAULT_MAX_LIVE_BOX_BYTES: usize = 32 * 1024 * 1024;
const DEFAULT_MAX_LIVE_BUFFER_BYTES: usize = 64 * 1024 * 1024;
const DEFAULT_MAX_SAMPLES_PER_FRAGMENT: usize = 65_536;

/// Configuration for the Sans-I/O incremental [`Fmp4StreamDemuxEngine`].
#[derive(Debug, Clone)]
pub struct Fmp4StreamDemuxConfig {
    pub demux: Mp4DemuxConfig,
    pub max_box_size: usize,
    pub max_buffer_bytes: usize,
    /// Maximum total samples permitted across all `trun`s inside a single `moof` fragment.
    pub max_samples_per_fragment: usize,
    /// Whether a subsequent `moov` initialization box may re-initialize track state mid-stream.
    pub allow_reinit_moov: bool,
}

impl Default for Fmp4StreamDemuxConfig {
    fn default() -> Self {
        Self {
            demux: Mp4DemuxConfig::default(),
            max_box_size: DEFAULT_MAX_LIVE_BOX_BYTES,
            max_buffer_bytes: DEFAULT_MAX_LIVE_BUFFER_BYTES,
            max_samples_per_fragment: DEFAULT_MAX_SAMPLES_PER_FRAGMENT,
            allow_reinit_moov: true,
        }
    }
}

struct PendingMoof {
    samples: Vec<FragmentSample>,
}

/// Pure Sans-I/O incremental fMP4 / CMAF stream demuxer suitable for async chunked HTTP streams.
pub struct Fmp4StreamDemuxEngine {
    config: Fmp4StreamDemuxConfig,
    buf: BytesMut,
    bytes_consumed: u64,
    ftyp_brand: Option<String>,
    file_info: Option<Mp4FileInfo>,
    video: Option<ActiveVideoState>,
    audio: Option<ActiveAudioState>,
    all_trex: Vec<TrackExtendsBox>,
    timeline_shift_ns: Option<i128>,
    pending_moof: Option<PendingMoof>,
    awaiting_mdat: bool,
    allow_optional_empty_mdat: bool,
}

impl Fmp4StreamDemuxEngine {
    pub fn new(config: Fmp4StreamDemuxConfig) -> Self {
        Self {
            config,
            buf: BytesMut::new(),
            bytes_consumed: 0,
            ftyp_brand: None,
            file_info: None,
            video: None,
            audio: None,
            all_trex: Vec::new(),
            timeline_shift_ns: None,
            pending_moof: None,
            awaiting_mdat: false,
            allow_optional_empty_mdat: false,
        }
    }

    #[inline]
    pub fn file_info(&self) -> Option<&Mp4FileInfo> {
        self.file_info.as_ref()
    }

    #[inline]
    pub fn buffered_bytes(&self) -> usize {
        self.buf.len()
    }

    #[inline]
    pub fn bytes_consumed(&self) -> u64 {
        self.bytes_consumed
    }

    /// Returns `true` when no partial box bytes remain buffered and no `moof` is waiting for its `mdat`.
    #[inline]
    pub fn is_at_box_boundary(&self) -> bool {
        self.buf.is_empty() && !self.awaiting_mdat
    }

    /// Feed an arbitrary byte slice into the demuxer, appending decoded frames to `out`.
    pub fn push_bytes(
        &mut self,
        chunk: &[u8],
        out: &mut Vec<MediaFrame>,
    ) -> Mp4AdapterResult<usize> {
        self.push_bytes_with_boxes(chunk, out, |_, _| {})
    }

    /// Feed an arbitrary byte slice into the demuxer, invoking `on_box(fourcc, raw_box_bytes)` for
    /// each complete top-level ISO BMFF box encountered and appending decoded frames to `out`.
    pub fn push_bytes_with_boxes<F>(
        &mut self,
        chunk: &[u8],
        out: &mut Vec<MediaFrame>,
        mut on_box: F,
    ) -> Mp4AdapterResult<usize>
    where
        F: FnMut(FourCC, &[u8]),
    {
        self.push_bytes_traced(chunk, out, |box_type, raw_box, _frames| {
            on_box(box_type, raw_box.as_ref());
        })
    }

    /// Feed an arbitrary byte slice into the demuxer, invoking
    /// `on_box(fourcc, raw_box_bytes, emitted_frames)` for each complete top-level ISO BMFF box
    /// encountered along with the exact slice of frames produced by handling that box.
    ///
    /// If handling a box fails mid-processing (for example mid-`mdat`), any partial frames emitted
    /// by that box are rolled back from `out` and `on_box(box_type, &raw_box, &[])` is invoked
    /// before returning the error.
    pub fn push_bytes_traced<F>(
        &mut self,
        chunk: &[u8],
        out: &mut Vec<MediaFrame>,
        mut on_box: F,
    ) -> Mp4AdapterResult<usize>
    where
        F: FnMut(FourCC, &Bytes, &[MediaFrame]),
    {
        if self
            .buf
            .len()
            .checked_add(chunk.len())
            .is_none_or(|total| total > self.config.max_buffer_bytes)
        {
            return Err(Mp4AdapterError::InvalidFragment(format!(
                "fMP4 stream buffer exceeded max_buffer_bytes ({})",
                self.config.max_buffer_bytes
            )));
        }
        if !chunk.is_empty() {
            self.buf.extend_from_slice(chunk);
        }

        let start_out = out.len();
        while let Some((box_type, header_size, total_size)) = self.peek_box_header()? {
            if self.buf.len() < total_size {
                break;
            }
            let box_start = self.bytes_consumed;
            let raw_box = self.buf.split_to(total_size).freeze();
            self.bytes_consumed = self.bytes_consumed.saturating_add(total_size as u64);

            let payload = raw_box.slice(header_size..total_size);
            let payload_start = box_start + header_size as u64;
            let box_frame_start = out.len();
            match self.handle_box(box_type, box_start, payload_start, payload, out) {
                Ok(()) => {
                    on_box(box_type, &raw_box, &out[box_frame_start..]);
                }
                Err(err) => {
                    out.truncate(box_frame_start);
                    on_box(box_type, &raw_box, &[]);
                    return Err(err);
                }
            }
        }

        Ok(out.len() - start_out)
    }

    /// Validate that the stream ended cleanly on a complete top-level box and fragment boundary.
    pub fn finish_eof(&self) -> Mp4AdapterResult<()> {
        if !self.buf.is_empty() {
            return Err(Mp4AdapterError::InvalidFragment(format!(
                "truncated trailing MP4 box ({} unparsed bytes)",
                self.buf.len()
            )));
        }
        if self.pending_moof.is_some() || self.awaiting_mdat {
            return Err(Mp4AdapterError::InvalidFragment(
                "unexpected EOF waiting for fragment mdat".into(),
            ));
        }
        if self.file_info.is_none() {
            return Err(Mp4AdapterError::MissingMoov);
        }
        Ok(())
    }

    fn peek_box_header(&self) -> Mp4AdapterResult<Option<(FourCC, usize, usize)>> {
        if self.buf.len() < 8 {
            return Ok(None);
        }
        let compact_size = u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]);
        let box_type = FourCC::new([self.buf[4], self.buf[5], self.buf[6], self.buf[7]]);
        if compact_size == 0 {
            return Err(Mp4AdapterError::InvalidFragment(format!(
                "open-ended {box_type} box (size=0) is unsupported in live fMP4 streams"
            )));
        }
        let (total_u64, mut header_size) = if compact_size == 1 {
            if self.buf.len() < 16 {
                return Ok(None);
            }
            let mut large = [0u8; 8];
            large.copy_from_slice(&self.buf[8..16]);
            (u64::from_be_bytes(large), 16usize)
        } else {
            (u64::from(compact_size), 8usize)
        };

        if box_type == FourCC::UUID {
            if self.buf.len() < header_size + 16 {
                return Ok(None);
            }
            header_size += 16;
        }

        if total_u64 < header_size as u64 {
            return Err(Mp4AdapterError::InvalidFragment(format!(
                "invalid {box_type} box size {total_u64} smaller than header {header_size}"
            )));
        }
        let total_size = usize::try_from(total_u64).map_err(|_| {
            Mp4AdapterError::InvalidFragment(format!("{box_type} box size exceeds platform usize"))
        })?;
        if total_size > self.config.max_box_size {
            return Err(Mp4AdapterError::InvalidFragment(format!(
                "{box_type} box size {total_size} exceeds max_box_size ({})",
                self.config.max_box_size
            )));
        }
        Ok(Some((box_type, header_size, total_size)))
    }

    fn handle_box(
        &mut self,
        box_type: FourCC,
        box_start: u64,
        payload_start: u64,
        payload: Bytes,
        out: &mut Vec<MediaFrame>,
    ) -> Mp4AdapterResult<()> {
        if box_type == FourCC::FTYP || box_type == FourCC::STYP {
            self.allow_optional_empty_mdat = false;
            let reinit_ftyp_allowed = box_type == FourCC::FTYP
                && self.file_info.is_some()
                && self.config.allow_reinit_moov;
            if (self.pending_moof.is_some() || self.awaiting_mdat) && !reinit_ftyp_allowed {
                return Err(Mp4AdapterError::InvalidFragment(
                    "encountered ftyp/styp before fragment mdat".into(),
                ));
            }
            let parsed = FileTypeBox::decode_exact(payload)?;
            if box_type == FourCC::FTYP || self.ftyp_brand.is_none() {
                self.ftyp_brand = Some(parsed.major_brand.to_string());
            }
            return Ok(());
        }

        if box_type == FourCC::MOOV {
            self.allow_optional_empty_mdat = false;
            if self.file_info.is_some() {
                if !self.config.allow_reinit_moov {
                    return Err(Mp4AdapterError::InvalidFragment(
                        "duplicate initialization moov box is disallowed by allow_reinit_moov=false"
                            .into(),
                    ));
                }
                self.pending_moof = None;
                self.awaiting_mdat = false;
                self.timeline_shift_ns = None;
            } else if self.pending_moof.is_some() || self.awaiting_mdat {
                return Err(Mp4AdapterError::InvalidFragment(
                    "encountered moov before fragment mdat".into(),
                ));
            }
            let moov = MovieBox::decode_exact(payload)?;
            let has_nonempty_stbl = moov
                .tracks
                .iter()
                .any(|t| t.mdia.minf.stbl.stsz.sample_count() > 0);
            if has_nonempty_stbl && !moov.has_mvex() {
                return Err(Mp4AdapterError::InvalidFragment(
                    "non-fragmented MP4 with sample tables is unsupported in streaming demuxer"
                        .into(),
                ));
            }

            let (video_state, audio_state) = init_selected_tracks(&moov, &self.config.demux)?;
            let duration_ns = compute_duration_ns(&moov, None, None);
            let startup_frames = build_startup_frames(
                video_state.as_ref(),
                audio_state.as_ref(),
                None,
                (duration_ns > 0).then_some(duration_ns as f64 / 1_000_000_000.0),
            );

            self.file_info = Some(Mp4FileInfo {
                major_brand: self.ftyp_brand.clone(),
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
            });
            self.all_trex = moov
                .mvex
                .as_ref()
                .map(|m| m.trexs.clone())
                .unwrap_or_default();
            self.video = video_state;
            self.audio = audio_state;
            out.extend(startup_frames);
            return Ok(());
        }

        if box_type == FourCC::MOOF {
            self.allow_optional_empty_mdat = false;
            if self.file_info.is_none() {
                return Err(Mp4AdapterError::InvalidFragment(
                    "encountered moof before initialization moov in stream".into(),
                ));
            }
            if self.pending_moof.is_some() || self.awaiting_mdat {
                return Err(Mp4AdapterError::InvalidFragment(
                    "encountered next moof before mdat for previous fragment".into(),
                ));
            }
            precheck_moof_sample_limit(&payload, self.config.max_samples_per_fragment)?;
            let moof = MovieFragmentBox::decode_exact(payload)?;
            let (total_samples, total_bytes) = count_moof_samples_and_bytes(
                &moof,
                &self.all_trex,
                self.config.max_samples_per_fragment,
            )?;
            let resolved = resolve_moof_samples(
                &moof,
                box_start,
                self.video.as_mut().map(|v| &mut v.frag),
                self.audio.as_mut().map(|a| &mut a.frag),
                &self.all_trex,
            )?;
            if total_samples == 0 || total_bytes == 0 {
                self.awaiting_mdat = false;
                self.pending_moof = None;
                self.allow_optional_empty_mdat = true;
            } else {
                self.awaiting_mdat = true;
                if !resolved.is_empty() {
                    self.pending_moof = Some(PendingMoof { samples: resolved });
                }
            }
            return Ok(());
        }

        if box_type == FourCC::MDAT {
            if self.file_info.is_none() {
                return Err(Mp4AdapterError::InvalidFragment(
                    "encountered mdat before initialization moov / moof".into(),
                ));
            }
            if !self.awaiting_mdat {
                if self.allow_optional_empty_mdat && payload.is_empty() {
                    self.allow_optional_empty_mdat = false;
                    return Ok(());
                }
                return Err(Mp4AdapterError::InvalidFragment(
                    "encountered mdat before initialization moov / moof".into(),
                ));
            }
            self.allow_optional_empty_mdat = false;
            self.awaiting_mdat = false;
            let Some(mut pending) = self.pending_moof.take() else {
                return Ok(());
            };
            let payload_end = payload_start + payload.len() as u64;
            let shift = *self.timeline_shift_ns.get_or_insert_with(|| {
                let min_ts = pending
                    .samples
                    .iter()
                    .map(|s| s.sample.dts_ns.min(s.sample.pts_ns))
                    .min()
                    .unwrap_or(0);
                if min_ts < 0 { -min_ts } else { 0 }
            });
            if shift != 0 {
                for s in &mut pending.samples {
                    s.sample.dts_ns += shift;
                    s.sample.pts_ns += shift;
                }
            }

            for &fs in &pending.samples {
                let end = fs
                    .sample
                    .file_offset
                    .checked_add(u64::from(fs.sample.size))
                    .ok_or_else(|| Mp4AdapterError::InvalidFragment("offset overflow".into()))?;
                if fs.sample.file_offset < payload_start || end > payload_end {
                    return Err(Mp4AdapterError::InvalidFragment(format!(
                        "fragment sample range [{}, {}) outside mdat [{}, {})",
                        fs.sample.file_offset, end, payload_start, payload_end
                    )));
                }
                let rel = (fs.sample.file_offset - payload_start) as usize;
                let raw = payload.slice(rel..rel + fs.sample.size as usize);
                match fs.kind {
                    FragmentTrackKind::Video => {
                        let v = self.video.as_mut().expect("video state exists");
                        let (cfg_opt, frame) =
                            build_video_frame(v, raw, fs.sample, fs.flags_explicit)?;
                        if let Some(cfg) = cfg_opt {
                            out.push(cfg);
                        }
                        out.push(frame);
                    }
                    FragmentTrackKind::Audio => {
                        let a = self.audio.as_mut().expect("audio state exists");
                        let (cfg_opt, frame) = build_audio_frame(a, raw, fs.sample)?;
                        if let Some(cfg) = cfg_opt {
                            out.push(cfg);
                        }
                        out.push(frame);
                    }
                }
            }
            return Ok(());
        }

        // Auxiliary boxes (`free`, `skip`, `sidx`, `prft`, `emsg`, `mfra`, `uuid`, etc.) are skipped safely.
        Ok(())
    }
}

/// Pre-scan raw `moof` child boxes (`traf` -> `trun`) before `MovieFragmentBox::decode_exact` so
/// zero-field `trun` boxes with huge `sample_count` cannot amplify allocations before checking
/// `max_samples_per_fragment`.
fn precheck_moof_sample_limit(moof_payload: &[u8], max_samples: usize) -> Mp4AdapterResult<()> {
    let mut reader = ByteReader::from_slice(moof_payload);
    let mut total_samples = 0usize;
    while reader.has_remaining() {
        let Ok(hdr) = BoxHeader::decode(&mut reader) else {
            break;
        };
        let payload_len = match hdr.payload_size {
            Some(sz) => match usize::try_from(sz) {
                Ok(n) if n <= reader.remaining() => n,
                _ => break,
            },
            None => reader.remaining(),
        };
        let Ok(mut sub) = reader.split_sub_reader(payload_len) else {
            break;
        };
        if hdr.box_type != FourCC::TRAF {
            continue;
        }
        while sub.has_remaining() {
            let Ok(child_hdr) = BoxHeader::decode(&mut sub) else {
                break;
            };
            let child_len = match child_hdr.payload_size {
                Some(sz) => match usize::try_from(sz) {
                    Ok(n) if n <= sub.remaining() => n,
                    _ => break,
                },
                None => sub.remaining(),
            };
            let Ok(mut trun_sub) = sub.split_sub_reader(child_len) else {
                break;
            };
            if child_hdr.box_type == FourCC::TRUN && trun_sub.remaining() >= 8 {
                let _version_flags = trun_sub.read_u32_be()?;
                let sample_count = trun_sub.read_u32_be()? as usize;
                total_samples = total_samples.checked_add(sample_count).ok_or_else(|| {
                    Mp4AdapterError::InvalidFragment("moof sample count overflow".into())
                })?;
                if total_samples > max_samples {
                    return Err(Mp4AdapterError::InvalidFragment(format!(
                        "moof sample count {total_samples} exceeds max_samples_per_fragment ({max_samples})"
                    )));
                }
            }
        }
    }
    Ok(())
}

fn count_moof_samples_and_bytes(
    moof: &MovieFragmentBox,
    all_trex: &[TrackExtendsBox],
    max_samples: usize,
) -> Mp4AdapterResult<(usize, u64)> {
    let mut total_samples = 0usize;
    let mut total_bytes = 0u64;
    for traf in &moof.trafs {
        let default_size = traf
            .tfhd
            .default_sample_size
            .or_else(|| {
                all_trex
                    .iter()
                    .find(|t| t.track_id == traf.tfhd.track_id)
                    .map(|t| t.default_sample_size)
            })
            .unwrap_or(0);
        for trun in &traf.truns {
            total_samples = total_samples
                .checked_add(trun.sample_count as usize)
                .ok_or_else(|| {
                    Mp4AdapterError::InvalidFragment("moof sample count overflow".into())
                })?;
            if total_samples > max_samples {
                return Err(Mp4AdapterError::InvalidFragment(format!(
                    "moof sample count {total_samples} exceeds max_samples_per_fragment ({max_samples})"
                )));
            }
            for s in &trun.samples {
                let sz = u64::from(s.size.unwrap_or(default_size));
                total_bytes = total_bytes.checked_add(sz).ok_or_else(|| {
                    Mp4AdapterError::InvalidFragment("moof total sample byte size overflow".into())
                })?;
            }
        }
    }
    Ok((total_samples, total_bytes))
}
