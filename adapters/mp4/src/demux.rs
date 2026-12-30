//! Indexed file input and the public demux configuration shared with streaming readers.
use std::{
    collections::{HashMap, VecDeque},
    io::{Read, Seek, SeekFrom},
};

use bytes::Bytes;
use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use media_core::{
    MediaFrame,
    sample::{SamplePayload, SampleSource},
};
use mp4_formats::{
    boxes::{FileTypeBox, MovieBox},
    fourcc::FourCC,
    header::BoxHeader,
};
use wire_codec::WireDecode;
use yams_diagnostics::{
    DiagnosticReport, DiagnosticSamples, FailureCount, SampleLevel, frame, reason,
};

use crate::{
    errors::{Mp4AdapterError, Mp4AdapterResult},
    fragment::{FragmentSample, FragmentTrackKind, MAX_FILE_FRAGMENT_SAMPLES, decode_moof},
    inventory::Mp4MoovTrackInventory,
    timeline::IndexedSample,
};

mod annex_b;
mod tracks;
pub use crate::av2::{
    bind_file_sample as bind_av2_file_sample, decode_all_layers as decode_av2_file_sample,
};
pub use annex_b::{Av2AnnexBExtractor, Av2DirectBinding, Av2DirectLayer};
pub use tracks::{
    Av2SampleProjection, DescriptionParameters, InbandConfigOutcome, InterpretedSample,
    ParameterChange, ParameterSnapshot, SampleInterpreter, SampleParameters, declared_duration,
};
pub(crate) use tracks::{
    DemuxTracks, IndexedTracks, PendingFragment, SampleTrace, validate_segmented_audio,
};

pub(crate) const MAX_IN_MEMORY_BOX_BYTES: u64 = 512 * 1024 * 1024;

/// Keep only the ftyp facts needed by file playback. A segment brand (styp)
/// can describe the stream, but cannot satisfy the AV2 file brand requirement.
#[derive(Clone, Copy, Default)]
pub(crate) struct FileProfile {
    major_brand: Option<FourCC>,
    av2: bool,
    pub(crate) cmaf: bool,
}

impl FileProfile {
    pub(crate) fn new(box_type: FourCC, brands: &FileTypeBox) -> Self {
        Self {
            major_brand: Some(brands.major_brand),
            av2: box_type == FourCC::FTYP && brands.has_compatible_brand(FourCC::AV02),
            cmaf: box_type == FourCC::FTYP
                && (brands.has_compatible_brand(FourCC::CMFC)
                    || brands.has_compatible_brand(FourCC::CMF2)),
        }
    }

    fn preceding(
        boxes: &[Mp4BoxLocation],
        reader: &mut (impl Read + Seek),
    ) -> Mp4AdapterResult<Self> {
        let previous = boxes
            .iter()
            .rev()
            .find(|b| b.box_type == FourCC::FTYP)
            .or_else(|| boxes.iter().find(|b| b.box_type == FourCC::STYP));
        let Some(loc) = previous else {
            return Ok(Self::default());
        };
        let brands = FileTypeBox::decode_exact(loc.read_payload(reader)?)?;
        Ok(Self::new(loc.box_type, &brands))
    }
    fn major_brand(self) -> Option<String> {
        self.major_brand.map(|brand| brand.to_string())
    }
}

/// Probe one complete top-level header, including a possible 64-bit size.
/// Consumes the header only. Use a prefix or a separate reader.
pub fn looks_like_mp4(mut reader: impl Read) -> bool {
    let Ok(Some(header)) = BoxHeader::read_from_reader(&mut reader) else {
        return false;
    };
    matches!(
        &header.box_type.0,
        b"ftyp" | b"styp" | b"moov" | b"moof" | b"mdat" | b"sidx" | b"free" | b"wide" | b"emsg"
    )
}

/// Configuration controlling track selection in [`Mp4Demuxer`] and [`crate::stream::Fmp4StreamDemuxer`].
#[derive(Debug, Clone)]
pub struct Mp4DemuxConfig {
    pub video_track_id: Option<u32>,
    pub audio_track_id: Option<u32>,
    pub include_video: bool,
    pub include_audio: bool,
    pub cenc_keys: crate::cenc::CencKeyRing,
    pub fallback_constant_iv: Option<[u8; 16]>,
    pub include_subtitles: bool,
}

impl Default for Mp4DemuxConfig {
    fn default() -> Self {
        Self {
            video_track_id: None,
            audio_track_id: None,
            include_video: true,
            include_audio: true,
            cenc_keys: crate::cenc::CencKeyRing::default(),
            fallback_constant_iv: None,
            include_subtitles: false,
        }
    }
}

/// Recoverable selection failures, retained when other tracks are playable.
#[derive(Debug, Clone)]
pub struct SkippedTracks {
    pub count: usize,
    pub first_failure: yams_diagnostics::DiagnosticReport,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct Ac3BitrateCorrection {
    pub track_id: u32,
    pub declared_bps: u32,
    pub actual_bps: u32,
}

/// One candidate rejected during automatic selection. Only a stable diagnostic
/// code is retained, never the sample, original error or key material.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SkippedTrack {
    pub track_id: u32,
    pub kind: FragmentTrackKind,
    pub reason: &'static str,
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
    /// First rejected track and total number skipped during selection.
    pub skipped_tracks: Option<std::sync::Arc<SkippedTracks>>,
    /// Track id and mandatory grouping type for each track removed by a fragment.
    pub skipped_essential_groups: Vec<(u32, FourCC)>,
    /// Last committed change from nominal dac3 bitrate to sync-frame bitrate.
    pub last_ac3_correction: Option<Ac3BitrateCorrection>,
    /// Each auto-selection rejection, including later mandatory fragment groups.
    pub skipped_track_details: Vec<SkippedTrack>,
    declared_duration: bool,
}

impl Mp4FileInfo {
    /// AV2-ISOBMFF §3.1 requires media, even when the samples are
    /// delivered in fragments after the initialization.
    pub(crate) fn check_av2_media(&self) -> Mp4AdapterResult<()> {
        if self.video_codec == Some(VideoCodecCommon::AV2) && self.total_video_samples == 0 {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "AV2 initialization has no video sample".into(),
            ));
        }
        Ok(())
    }
}

/// The reader owns the counters across initialization periods. Snapshots can
/// be cloned, rewound, or merged without replaying a consumed warning.
#[derive(Default)]
pub(crate) struct DemuxDiagnostics {
    selection: FailureCount,
    groups: FailureCount,
    corrections: FailureCount,
    pending: DiagnosticSamples,
}

impl DemuxDiagnostics {
    pub(crate) fn init(&mut self, info: &Mp4FileInfo) {
        if let Some(skipped) = &info.skipped_tracks
            && let Some(count) = self.selection.record()
        {
            self.pending.record(
                SampleLevel::Warning,
                frame!(
                    "mp4.select_tracks",
                    skipped = skipped.count,
                    has_video = info.video_track_id.is_some(),
                    has_audio = info.audio_track_id.is_some()
                ),
                skipped.first_failure.clone(),
                count,
            );
        }
        if let Some(correction) = info.last_ac3_correction {
            self.correction(correction);
        }
    }

    fn group(&mut self, track_id: u32, grouping_type: FourCC) {
        if let Some(count) = self.groups.record() {
            self.pending.record(
                SampleLevel::Warning,
                frame!(
                    "mp4.select_tracks",
                    track_id,
                    grouping_type = grouping_type.to_be_u32()
                ),
                DiagnosticReport::from_reason(reason!("mp4.unsupported_essential_group")),
                count,
            );
        }
    }

    fn correction(&mut self, correction: Ac3BitrateCorrection) {
        if let Some(count) = self.corrections.record() {
            self.pending.record(
                SampleLevel::Warning,
                frame!(
                    "mp4.confirm_audio",
                    track_id = correction.track_id,
                    declared_bps = correction.declared_bps,
                    actual_bps = correction.actual_bps
                ),
                DiagnosticReport::from_reason(reason!("mp4.ac3_bitrate_corrected")),
                count,
            );
        }
    }

    pub(crate) fn take(&mut self) -> DiagnosticSamples {
        std::mem::take(&mut self.pending)
    }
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

/// Decode bounds of the delivered A/V samples, including the last stts or
/// trun duration. Movie presentation duration can include other tracks and
/// edits, and need not describe the coded samples a publisher will repeat.
#[derive(Default)]
pub struct Mp4DecodeSpan {
    last_ns: u64,
    // Both endpoints are nanoseconds multiplied by their track timescale.
    // Keep sub-ns remainders until computing a particular repeat offset.
    first: Option<(u128, u32)>,
    end: Option<(u128, u32)>,
}

impl Mp4DecodeSpan {
    pub fn observe(&mut self, sample: &Mp4DemuxFrame) -> Mp4AdapterResult<()> {
        if !matches!(
            sample.frame,
            MediaFrame::Video { .. } | MediaFrame::Audio { .. }
        ) {
            return Ok(());
        }
        let Some(SamplePayload::Data { clock, .. }) = sample.source.map(|s| s.payload) else {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "missing decoded sample clock".into(),
            ));
        };
        let dts = sample.frame.get_decode_timestamp_ns();
        let scale = clock.timescale.get();
        // Preserve edits and the common preroll shift already applied by
        // the demuxer. Both stbl and trun truncate ticks at the ns boundary.
        let start = u128::from(dts) * u128::from(scale)
            + (u128::from(clock.dts) * 1_000_000_000) % u128::from(scale);
        let end = start + u128::from(clock.duration) * 1_000_000_000;
        if end > u128::from(u64::MAX) * u128::from(scale) {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "sample decode end overflow".into(),
            ));
        }
        if self
            .first
            .is_none_or(|(prev, rate)| start * u128::from(rate) < prev * u128::from(scale))
        {
            self.first = Some((start, scale));
        }
        self.last_ns = self.last_ns.max(dts);
        if self
            .end
            .is_none_or(|(prev, rate)| end * u128::from(rate) > prev * u128::from(scale))
        {
            self.end = Some((end, scale));
        }
        Ok(())
    }

    /// Shift every selected track by the same amount, rounding once from
    /// the original epoch even for long-running loops.
    pub fn repeat_offset_ns(&self, repeats: u64) -> Mp4AdapterResult<u64> {
        let invalid = || Mp4AdapterError::InvalidSampleTable("no advancing A/V decode span".into());
        let (end, scale) = self.end.ok_or_else(invalid)?;
        let scale = u128::from(scale);
        if end / scale <= u128::from(self.last_ns) {
            return Err(invalid());
        }
        let (first, first_scale) = self.first.ok_or_else(invalid)?;
        // Each endpoint fits u64 ns and the product of the two u32
        // timescales fits u64. Even mixed timescales remain exact in u128.
        let span = end * u128::from(first_scale) - first * scale;
        let scale = scale * u128::from(first_scale);
        let repeats = u128::from(repeats);
        let offset = (span / scale) * repeats + ((span % scale) * repeats + scale / 2) / scale;
        u64::try_from(offset)
            .map_err(|_| Mp4AdapterError::InvalidSampleTable("repeat offset overflow".into()))
    }
}

/// Seekable ISO BMFF / MP4 & fMP4 demuxer emitting DTS-interleaved [`MediaFrame`]s.
pub struct Mp4Demuxer<R> {
    reader: R,
    file_len: u64,
    file_info: Mp4FileInfo,
    diagnostics: DemuxDiagnostics,
    boxes: Vec<Mp4BoxLocation>,
    init_box: usize,
    config: Mp4DemuxConfig,
    startup_frames: Vec<Mp4DemuxFrame>,
    queued: VecDeque<Mp4DemuxFrame>,
    initial_info: Mp4FileInfo,
    initial_profile: FileProfile,
    profile: FileProfile,
    initial_tracks: DemuxTracks,
    tracks: DemuxTracks,
    video_samples: Vec<IndexedSample>,
    video_cursor: usize,
    audio_samples: Vec<IndexedSample>,
    audio_cursor: usize,
    fragment_cursor: usize,
    current_fragment: Option<usize>,
    pending_frag_samples: VecDeque<(
        FragmentSample,
        Option<mp4_formats::boxes::cenc::SampleEncryptionEntry>,
    )>,
}

/// A bounded top-level index is useful even when a media segment has no
/// initialization. Keep its reader attached so offsets cannot be replayed
/// against another file.
pub struct Mp4File<R> {
    reader: R,
    boxes: Vec<Mp4BoxLocation>,
    file_len: u64,
}

impl<R: Read + Seek> Mp4File<R> {
    pub fn scan(mut reader: R) -> Mp4AdapterResult<Self> {
        let file_len = reader.seek(SeekFrom::End(0))?;
        reader.seek(SeekFrom::Start(0))?;

        let mut boxes = Vec::new();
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
            boxes.push(Mp4BoxLocation {
                box_type: header.box_type,
                start: cur_pos - header.header_size,
                payload_start: cur_pos,
                end,
            });
            reader.seek(SeekFrom::Start(end))?;
            if header.payload_size.is_none() {
                break;
            }
        }
        Ok(Self {
            reader,
            boxes,
            file_len,
        })
    }

    pub fn boxes(&self) -> &[Mp4BoxLocation] {
        &self.boxes
    }

    /// Enumerate every declared `moov/trak` across all `moov` boxes in file order without
    /// running playback track selection or consuming this scanned file handle.
    pub fn inventory_tracks(&mut self) -> Mp4AdapterResult<Vec<Mp4MoovTrackInventory>> {
        let mut inventories = Vec::new();
        for (moov_idx, loc) in self.boxes.iter().enumerate() {
            if loc.box_type != FourCC::MOOV {
                continue;
            }
            let payload = loc.read_payload(&mut self.reader)?;
            let next_moov = self.next_initialization(moov_idx);
            let mut inventory =
                Mp4MoovTrackInventory::from_moov_payload(moov_idx, loc.payload_start, payload)?;
            // Bind counts only to declared IDs in this initialization. Fragment
            // declarations include tracks the playback demuxer will never select.
            let mut fragments = self.boxes[moov_idx + 1..next_moov]
                .iter()
                .filter(|b| b.box_type == FourCC::MOOF)
                .peekable();
            if fragments.peek().is_some() {
                inventory.is_fragmented = true;
                // Match the indexer's first declaration if an ID is repeated.
                let mut tracks = HashMap::new();
                for track in &mut inventory.tracks {
                    tracks.entry(track.track_id).or_insert(track);
                }
                for fragment in fragments {
                    let payload = fragment.read_payload(&mut self.reader)?;
                    let moof = decode_moof(payload, MAX_FILE_FRAGMENT_SAMPLES)?;
                    for traf in &moof.trafs {
                        if let Some(track) = tracks.get_mut(&traf.tfhd.track_id) {
                            track.add_fragment(traf)?;
                        }
                    }
                }
            }
            inventories.push(inventory);
        }
        Ok(inventories)
    }

    /// Open one initialization independently, stopping before the next moov.
    /// Sample offsets remain absolute. Add the returned box index to the
    /// demuxer's local indices to address the original recording's box list.
    pub fn demux_initialization(
        &mut self,
        init_box: usize,
        config: Mp4DemuxConfig,
    ) -> Mp4AdapterResult<(usize, Mp4Demuxer<&mut R>)> {
        if self
            .boxes
            .get(init_box)
            .is_none_or(|b| b.box_type != FourCC::MOOV)
        {
            return Err(Mp4AdapterError::MissingMoov);
        }
        // A flat MP4 may place its mdat before the first moov. Later
        // initializations must never read samples belonging to an earlier one.
        let first = if self.boxes[..init_box]
            .iter()
            .rev()
            .any(|b| b.box_type == FourCC::MOOV)
        {
            init_box
        } else {
            0
        };
        let end = self.next_initialization(init_box);
        let profile = FileProfile::preceding(&self.boxes[..init_box], &mut self.reader)?;
        let period = Mp4File {
            reader: &mut self.reader,
            boxes: self.boxes[first..end].to_vec(),
            file_len: self.boxes.get(end).map_or(self.file_len, |b| b.start),
        };
        Ok((first, Mp4Demuxer::from_file(period, config, profile)?))
    }

    fn next_initialization(&self, init_box: usize) -> usize {
        self.boxes[init_box + 1..]
            .iter()
            .position(|b| b.box_type == FourCC::MOOV)
            .map_or(self.boxes.len(), |rel| init_box + 1 + rel)
    }

    pub fn demux(mut self, config: Mp4DemuxConfig) -> Mp4AdapterResult<Mp4Demuxer<R>> {
        let first = self
            .boxes
            .iter()
            .position(|b| b.box_type == FourCC::MOOV)
            .ok_or(Mp4AdapterError::MissingMoov)?;
        let profile = FileProfile::preceding(&self.boxes[..first], &mut self.reader)?;
        Mp4Demuxer::from_file(self, config, profile)
    }
}

impl Mp4BoxLocation {
    fn read_payload(&self, reader: &mut (impl Read + Seek)) -> Mp4AdapterResult<Bytes> {
        reader.seek(SeekFrom::Start(self.payload_start))?;
        read_box_payload(reader, self.box_type, self.end - self.payload_start)
    }
}

fn locate_initialization(
    startup_frames: Vec<MediaFrame>,
    tracks: &DemuxTracks,
    init_box: usize,
) -> Vec<Mp4DemuxFrame> {
    startup_frames
        .into_iter()
        .zip(tracks.startup_sources())
        .map(|(frame, source)| Mp4DemuxFrame {
            frame,
            source,
            init_box,
            media_box: None,
            fragment_box: None,
        })
        .collect()
}

impl<R: Read + Seek> Mp4Demuxer<R> {
    pub fn open(reader: R, config: Mp4DemuxConfig) -> Mp4AdapterResult<Self> {
        Mp4File::scan(reader)?.demux(config)
    }

    fn from_file(
        file: Mp4File<R>,
        config: Mp4DemuxConfig,
        profile: FileProfile,
    ) -> Mp4AdapterResult<Self> {
        let Mp4File {
            mut reader,
            boxes,
            file_len,
        } = file;
        let init_box = boxes
            .iter()
            .position(|b| b.box_type == FourCC::MOOV)
            .ok_or(Mp4AdapterError::MissingMoov)?;
        let loc = boxes[init_box];
        let payload = loc.read_payload(&mut reader)?;
        let moov = MovieBox::decode_exact(payload.clone())?;
        let header_size = loc.payload_start - loc.start;
        let has_fragments = boxes[init_box + 1..]
            .iter()
            .any(|b| b.box_type == FourCC::MOOF);
        let IndexedTracks {
            mut tracks,
            file_info,
            startup_frames,
            video_samples,
            audio_samples,
        } = DemuxTracks::open_indexed(
            &moov,
            &config,
            profile,
            moov.has_mvex() || has_fragments,
            Some(file_len),
            |id, sample| {
                read_sample_bytes(&mut reader, &boxes, file_len, id, sample)
                    .map(|(raw, _)| Some(raw))
            },
        )?;
        tracks.bind_records(&moov, &payload, loc.start, header_size);
        let startup_frames = locate_initialization(startup_frames, &tracks, init_box);
        let queued = VecDeque::from(startup_frames.clone());
        let mut diagnostics = DemuxDiagnostics::default();
        diagnostics.init(&file_info);

        Ok(Self {
            reader,
            file_len,
            init_box,
            config,
            boxes,
            initial_info: file_info.clone(),
            initial_profile: profile,
            profile,
            file_info,
            diagnostics,
            startup_frames,
            queued,
            initial_tracks: tracks.clone(),
            tracks,
            video_samples,
            video_cursor: 0,
            audio_samples,
            audio_cursor: 0,
            // Flat sample offsets can point back into an earlier mdat, but
            // a moof cannot borrow a future initialization's descriptions.
            fragment_cursor: init_box + 1,
            current_fragment: None,
            pending_frag_samples: VecDeque::new(),
        })
    }

    /// Byte length used to bound this recording when the box index was built.
    pub fn file_len(&self) -> u64 {
        self.file_len
    }

    /// Track selection and statistics for the current initialization period.
    pub fn file_info(&self) -> &Mp4FileInfo {
        &self.file_info
    }

    /// Drain newly committed, rate-limited warnings without changing the file summary.
    pub fn take_diagnostics(&mut self) -> DiagnosticSamples {
        self.diagnostics.take()
    }

    /// Reset all track and fragment cursors and re-queue initial `Metadata`/`VideoConfig`/`AudioConfig` frames.
    pub fn rewind(&mut self) -> Mp4AdapterResult<()> {
        self.video_cursor = 0;
        self.audio_cursor = 0;
        self.tracks = self.initial_tracks.clone();
        self.init_box = self
            .boxes
            .iter()
            .position(|b| b.box_type == FourCC::MOOV)
            .ok_or(Mp4AdapterError::MissingMoov)?;
        self.fragment_cursor = self.init_box + 1;
        self.current_fragment = None;
        self.file_info = self.initial_info.clone();
        self.profile = self.initial_profile;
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
        let frame = self.read_next()?;
        if frame.is_none() {
            self.file_info.check_av2_media()?;
        }
        Ok(frame)
    }

    fn read_next(&mut self) -> Mp4AdapterResult<Option<Mp4DemuxFrame>> {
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
            return self.read_sample(FragmentSample { kind, sample }, None, false);
        }

        // 2. Drain `moof` fragments (fMP4 or hybrid MP4).
        if !self.file_info.is_fragmented {
            return Ok(None);
        }

        while self.pending_frag_samples.is_empty() {
            if !self
                .load_next_fragment()
                .inspect_err(|_| self.tracks.invalidate_av2())?
            {
                return Ok(None);
            }
            if let Some(startup) = self.queued.pop_front() {
                return Ok(Some(startup));
            }
        }

        let (fs, senc_entry) = self
            .pending_frag_samples
            .pop_front()
            .expect("pending fragment sample available");
        self.read_sample(fs, senc_entry, true)
    }

    fn load_next_fragment(&mut self) -> Mp4AdapterResult<bool> {
        while let Some(loc) = self.boxes.get(self.fragment_cursor) {
            let index = self.fragment_cursor;
            self.fragment_cursor += 1;
            if loc.box_type == FourCC::FTYP {
                let brands = FileTypeBox::decode_exact(loc.read_payload(&mut self.reader)?)?;
                self.profile = FileProfile::new(loc.box_type, &brands);
                continue;
            }
            if loc.box_type == FourCC::MOOV && index > self.init_box {
                self.file_info.check_av2_media()?;
                // A recorded live stream can repeat an initialization and
                // even assign an existing track id to a different codec.
                let payload = loc.read_payload(&mut self.reader)?;
                let moov = MovieBox::decode_exact(payload.clone())?;
                let (mut tracks, info, frames) =
                    DemuxTracks::open_stream(&moov, &self.config, self.profile)?;
                tracks.bind_records(&moov, &payload, loc.start, loc.payload_start - loc.start);
                self.queued
                    .extend(locate_initialization(frames, &tracks, index));
                self.tracks = tracks;
                self.init_box = index;
                self.current_fragment = None;
                self.diagnostics.init(&info);
                self.file_info = info;
                return Ok(true);
            }
            if loc.box_type != FourCC::MOOF {
                continue;
            }
            let bytes = loc.read_payload(&mut self.reader)?;
            let moof = decode_moof(bytes, MAX_FILE_FRAGMENT_SAMPLES)?;
            let pending = self.tracks.prepare_fragment(
                &moof,
                loc.start,
                &mut self.file_info,
                &mut self.diagnostics,
            )?;
            self.tracks = pending.tracks;
            if !pending.samples.is_empty() {
                self.current_fragment = Some(index);
                self.pending_frag_samples.extend(pending.samples);
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn read_sample(
        &mut self,
        fs: FragmentSample,
        senc_entry: Option<mp4_formats::boxes::cenc::SampleEncryptionEntry>,
        from_fragment: bool,
    ) -> Mp4AdapterResult<Option<Mp4DemuxFrame>> {
        let (raw, media_box) = read_sample_bytes(
            &mut self.reader,
            &self.boxes,
            self.file_len,
            self.tracks.track_id(fs.kind),
            fs.sample,
        )
        .inspect_err(|_| {
            if matches!(fs.kind, FragmentTrackKind::Video) {
                self.tracks.invalidate_av2();
            }
        })?;
        let loc = self.boxes[media_box];
        let (config, frames) =
            self.tracks
                .decode_sample(fs, raw, senc_entry.as_ref(), from_fragment)?;
        if self.current_fragment.is_some() {
            self.tracks
                .record_sample(&mut self.file_info, fs, &mut self.diagnostics);
        } else {
            self.tracks
                .confirm_audio_info(&mut self.file_info, fs, &mut self.diagnostics);
        }
        let (config_source, source) = self.tracks.sources(fs, loc.start);
        let located = |frame, source| Mp4DemuxFrame {
            frame,
            source,
            init_box: self.init_box,
            fragment_box: self.current_fragment,
            media_box: Some(media_box),
        };
        let mut iter = frames.into_iter().map(|f| located(f, Some(source)));
        let Some(first_frame) = iter.next() else {
            return Ok(None);
        };
        if let Some(config) = config {
            self.queued.push_back(first_frame);
            self.queued.extend(iter);
            return Ok(Some(located(config, config_source)));
        }
        self.queued.extend(iter);
        Ok(Some(first_frame))
    }
}

fn read_sample_bytes(
    reader: &mut (impl Read + Seek),
    boxes: &[Mp4BoxLocation],
    file_len: u64,
    track_id: u32,
    sample: IndexedSample,
) -> Mp4AdapterResult<(Bytes, usize)> {
    let end = sample
        .file_offset
        .checked_add(u64::from(sample.size))
        .ok_or_else(|| Mp4AdapterError::InvalidFragment("sample offset overflow".into()))?;
    if end > file_len {
        return Err(Mp4AdapterError::SampleOutOfBounds {
            track_id,
            sample_index: 0,
            offset: sample.file_offset,
            size: sample.size,
            file_len,
        });
    }

    let media_box = boxes.partition_point(|b| b.end <= sample.file_offset);
    boxes
        .get(media_box)
        .filter(|b| {
            b.box_type == FourCC::MDAT && b.payload_start <= sample.file_offset && end <= b.end
        })
        .ok_or_else(|| {
            Mp4AdapterError::InvalidSampleTable(format!(
                "sample range [{}, {end}) outside mdat payload",
                sample.file_offset
            ))
        })?;
    if u64::from(sample.size) > MAX_IN_MEMORY_BOX_BYTES {
        return Err(Mp4AdapterError::InvalidSampleTable(
            "sample exceeds memory budget".into(),
        ));
    }
    reader.seek(SeekFrom::Start(sample.file_offset))?;
    let bytes = read_box_payload(reader, FourCC::MDAT, u64::from(sample.size))?;
    Ok((bytes, media_box))
}

const READ_BOX_CHUNK_BYTES: usize = 64 * 1024;

fn read_chunk(reader: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    loop {
        match reader.read(buf) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            result => return result,
        }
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
    let mut out = Vec::with_capacity(len.min(READ_BOX_CHUNK_BYTES));
    let mut chunk = [0u8; 16 * 1024];
    let mut remaining = len;
    while remaining > 0 {
        let want = remaining.min(chunk.len());
        let n = read_chunk(reader, &mut chunk[..want])?;
        if n == 0 {
            return Err(Mp4AdapterError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!("unexpected EOF reading box {box_type} payload"),
            )));
        }
        out.extend_from_slice(&chunk[..n]);
        remaining -= n;
    }
    Ok(Bytes::from(out))
}

pub(crate) fn read_bounded_to_end<R: Read>(
    reader: &mut R,
    box_type: FourCC,
    max_bytes: u64,
) -> Mp4AdapterResult<Bytes> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        // Probe at most one byte beyond the budget, including at an exact boundary.
        let remaining = max_bytes.saturating_sub(out.len() as u64);
        let want = remaining.saturating_add(1).min(chunk.len() as u64) as usize;
        let n = read_chunk(reader, &mut chunk[..want])?;
        if n == 0 {
            break;
        }
        let new_len = (out.len() as u64).saturating_add(n as u64);
        if new_len > max_bytes {
            return Err(Mp4AdapterError::InvalidFragment(format!(
                "open-ended {box_type} box exceeds in-memory cap ({max_bytes} bytes)"
            )));
        }
        out.extend_from_slice(&chunk[..n]);
    }
    Ok(Bytes::from(out))
}

pub(crate) fn discard_box_payload<R: Read>(
    reader: &mut R,
    payload_len: Option<u64>,
) -> Mp4AdapterResult<()> {
    let mut scratch = [0u8; 16 * 1024];
    match payload_len {
        Some(mut rem) => {
            while rem > 0 {
                let to_read = rem.min(scratch.len() as u64) as usize;
                reader.read_exact(&mut scratch[..to_read])?;
                rem -= to_read as u64;
            }
        }
        None => loop {
            let n = read_chunk(reader, &mut scratch)?;
            if n == 0 {
                break;
            }
        },
    }
    Ok(())
}
