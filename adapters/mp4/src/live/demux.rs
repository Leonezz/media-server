use bytes::{Bytes, BytesMut};

use media_core::{MediaFrame, sample::SampleSource};
use mp4_formats::{
    boxes::{
        Av2SampleEntryKind, FileTypeBox, HandlerType, MovieBox, MovieFragmentBox, SampleEntry,
        TrackExtendsBox, VvcSampleEntryKind,
    },
    errors::Mp4FormatError,
    fourcc::FourCC,
    header::BoxHeader,
};
use wire_codec::{WireCodecError, WireDecode};

use crate::{
    demux::{
        DemuxDiagnostics, DemuxTracks, FileProfile, Mp4DemuxConfig, Mp4FileInfo, PendingFragment,
        SampleTrace, validate_segmented_audio,
    },
    errors::{Mp4AdapterError, Mp4AdapterResult},
    fragment::decode_moof,
    track::{ManifestCodecs, MpegAudioDeclaration},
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Delivery {
    Continuous,
    Http,
    Cmaf,
    Manifest {
        source: ManifestSource,
        codecs: ManifestCodecs,
        init: ManifestInit,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ManifestSource {
    Playlist,
    Dash(Option<MpegAudioDeclaration>),
}

impl ManifestSource {
    fn required_init(self) -> ManifestInit {
        match self {
            Self::Dash(Some(_)) => ManifestInit::NeedFileType,
            Self::Playlist | Self::Dash(None) => ManifestInit::NeedMovie,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ManifestInit {
    Current,
    NeedFileType,
    NeedMovie,
}

impl Delivery {
    fn awaiting_init(self) -> bool {
        matches!(self, Self::Manifest { init, .. } if init != ManifestInit::Current)
    }

    fn check_brands(&mut self, box_type: FourCC, brands: &FileTypeBox) -> Mp4AdapterResult<()> {
        let Self::Manifest {
            source: ManifestSource::Dash(Some(_)),
            init,
            ..
        } = self
        else {
            return Ok(());
        };
        let cmaf = [
            FourCC::CMFC,
            FourCC::CMF2,
            FourCC::CMFF,
            FourCC::CMFL,
            FourCC::CMFS,
        ]
        .into_iter()
        .any(|brand| brands.has_compatible_brand(brand));
        let allowed = match box_type {
            FourCC::FTYP => &[FourCC::ISO5, FourCC::ISO6, FourCC::DASH][..],
            _ => &[FourCC::MSDH, FourCC::MSIX][..],
        };
        if cmaf
            || !allowed
                .iter()
                .any(|&brand| brands.has_compatible_brand(brand))
        {
            return Err(Mp4AdapterError::DashAudioBrand { box_type });
        }
        if box_type == FourCC::FTYP {
            *init = ManifestInit::NeedMovie;
        }
        Ok(())
    }

    fn validate_movie(self, moov: &MovieBox) -> Mp4AdapterResult<()> {
        match self {
            Self::Continuous | Self::Http => Ok(()),
            Self::Cmaf
            | Self::Manifest {
                source: ManifestSource::Playlist,
                ..
            } => validate_segmented_audio(moov, None),
            Self::Manifest {
                source: ManifestSource::Dash(mpeg_audio),
                init,
                ..
            } => {
                if mpeg_audio.is_some() && init != ManifestInit::NeedMovie {
                    return Err(Mp4AdapterError::DashAudioBrand {
                        box_type: FourCC::FTYP,
                    });
                }
                validate_segmented_audio(moov, mpeg_audio)
            }
        }
    }
}

/// Pure Sans-I/O incremental fMP4 / CMAF stream demuxer suitable for async chunked HTTP streams.
pub struct Fmp4StreamDemuxEngine {
    config: Fmp4StreamDemuxConfig,
    delivery: Delivery,
    buf: BytesMut,
    bytes_consumed: u64,
    profile: Option<FileProfile>,
    file_info: Option<Mp4FileInfo>,
    diagnostics: DemuxDiagnostics,
    tracks: DemuxTracks,
    pending_moof: Option<PendingFragment>,
    allow_optional_empty_mdat: bool,
    segment_base_ns: Option<u64>,
    pending_v0_emsgs: Vec<mp4_formats::boxes::EventMessageBox>,
}

impl Fmp4StreamDemuxEngine {
    pub fn new(config: Fmp4StreamDemuxConfig) -> Self {
        Self {
            config,
            delivery: Delivery::Continuous,
            buf: BytesMut::new(),
            bytes_consumed: 0,
            profile: None,
            file_info: None,
            diagnostics: DemuxDiagnostics::default(),
            tracks: DemuxTracks::default(),
            pending_moof: None,
            allow_optional_empty_mdat: false,
            segment_base_ns: None,
            pending_v0_emsgs: Vec::new(),
        }
    }

    /// Update the fallback constant IV supplied by an external manifest (e.g. HLS `#EXT-X-KEY` `IV=`).
    pub fn set_fallback_constant_iv(&mut self, iv: Option<[u8; 16]>) {
        self.config.demux.fallback_constant_iv = iv;
        self.tracks.set_fallback_constant_iv(iv);
        if let Some(pending) = self.pending_moof.as_mut() {
            pending.tracks.set_fallback_constant_iv(iv);
        }
    }

    /// A requested video track cannot silently disappear from HTTP playback
    /// when a VVC or AV2 description fails. Recording inspection can still
    /// read the other tracks through [`Self::new`].
    pub fn new_http(config: Fmp4StreamDemuxConfig) -> Self {
        Self {
            delivery: Delivery::Http,
            ..Self::new(config)
        }
    }

    /// Require every audio description in each initialization to match a
    /// supported CMAF profile, including unselected audio tracks. Reject
    /// fallback to audio alone when requested VVC or AV2 video cannot be read.
    pub fn new_cmaf(config: Fmp4StreamDemuxConfig) -> Self {
        Self {
            delivery: Delivery::Cmaf,
            ..Self::new(config)
        }
    }

    /// Segmented playback also requires a supported codec declaration
    /// in the manifest. AV2 carriage alone does not establish one.
    pub fn new_manifest(config: Fmp4StreamDemuxConfig) -> Self {
        Self::segmented(config, ManifestSource::Playlist)
    }

    /// DASH may explicitly declare MPEG audio in a compatible ISO BMFF profile.
    pub fn new_dash(config: Fmp4StreamDemuxConfig) -> Self {
        Self::segmented(config, ManifestSource::Dash(None))
    }

    fn segmented(config: Fmp4StreamDemuxConfig, source: ManifestSource) -> Self {
        Self {
            delivery: Delivery::Manifest {
                source,
                codecs: ManifestCodecs::default(),
                init: source.required_init(),
            },
            ..Self::new(config)
        }
    }

    /// A new selected declaration cannot reuse the prior tracks or file brands.
    pub fn set_manifest_codecs(&mut self, codecs: ManifestCodecs) {
        if self.config.demux.include_video
            && let Delivery::Manifest {
                source,
                codecs: current,
                init,
            } = &mut self.delivery
            && *current != codecs
        {
            *current = codecs;
            *init = source.required_init();
            self.profile = None;
        }
    }

    /// Changing the DASH declaration requires a fresh initialization, including
    /// a compatible file type before a declared MPEG audio movie.
    pub fn select_dash_mpeg_audio(&mut self, declaration: Option<MpegAudioDeclaration>) {
        if let Delivery::Manifest { source, init, .. } = &mut self.delivery
            && let ManifestSource::Dash(current) = source
            && *current != declaration
        {
            *current = declaration;
            *init = source.required_init();
            self.profile = None;
        }
    }

    #[inline]
    pub fn file_info(&self) -> Option<&Mp4FileInfo> {
        self.file_info.as_ref()
    }

    /// Drain warnings from committed boxes, including a prefix before a later failure.
    pub fn take_diagnostics(&mut self) -> yams_diagnostics::DiagnosticSamples {
        self.diagnostics.take()
    }

    fn active_tracks(&self) -> &DemuxTracks {
        self.pending_moof
            .as_ref()
            .map_or(&self.tracks, |pending| &pending.tracks)
    }

    #[inline]
    pub fn has_committed_timeline(&self) -> bool {
        self.active_tracks().timeline_committed()
    }

    /// Reset the committed presentation timeline across an explicit Period or
    /// discontinuity boundary before initializing the new epoch's `moov`.
    pub fn reset_timeline(&mut self) {
        self.pending_moof = None;
        self.allow_optional_empty_mdat = false;
        self.segment_base_ns = None;
        self.pending_v0_emsgs.clear();
        self.tracks.reset_timeline();
    }

    /// Pair two initialized renditions on one presentation clock. Before either
    /// demuxer starts a media fragment, recompute the maximum declared preroll;
    /// once either has started media, inherit the committed clock.
    pub fn pair_timelines(&mut self, peer: &mut Self) {
        if self.file_info.is_some()
            && peer.file_info.is_some()
            && self.pending_moof.is_none()
            && peer.pending_moof.is_none()
            && !self.tracks.timeline_committed()
            && !peer.tracks.timeline_committed()
        {
            self.tracks.pair_uncommitted(&mut peer.tracks);
            return;
        }
        self.align_timeline_with(peer);
        peer.align_timeline_with(self);
    }

    /// Bind a newly initialized rendition to a companion or previous decoder
    /// on the same timeline. Never change a clock after media has started.
    pub fn align_timeline_with(&mut self, peer: &Self) {
        if self.file_info.is_some() && peer.file_info.is_some() && self.pending_moof.is_none() {
            self.tracks.align_timeline_with(peer.active_tracks());
        }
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
        self.buf.is_empty() && self.pending_moof.is_none()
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
        on_box: F,
    ) -> Mp4AdapterResult<usize>
    where
        F: FnMut(FourCC, &Bytes, &[MediaFrame]),
    {
        self.push_bytes_with_sources(chunk, out, None, on_box)
    }

    /// When requested, append one source per committed frame, in delivery order.
    /// A malformed box rolls back its entire frame and source batch together.
    pub fn push_bytes_with_sources<F>(
        &mut self,
        chunk: &[u8],
        out: &mut Vec<MediaFrame>,
        mut sources: Option<&mut Vec<Option<SampleSource>>>,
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
            let trace_start = sources.as_ref().map_or(0, |s| s.len());
            match self.handle_box(
                box_type,
                box_start,
                payload_start,
                payload,
                out,
                sources.as_deref_mut(),
            ) {
                Ok(()) => {
                    on_box(box_type, &raw_box, &out[box_frame_start..]);
                }
                Err(err) => {
                    self.tracks.invalidate_av2();
                    if let Some(pending) = self.pending_moof.as_mut() {
                        pending.tracks.invalidate_av2();
                    }
                    out.truncate(box_frame_start);
                    if let Some(sources) = sources {
                        sources.truncate(trace_start);
                    }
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
            return Err(Mp4AdapterError::TruncatedBox {
                offset: self.bytes_consumed,
                buffered: self.buf.len(),
            });
        }
        if self.pending_moof.is_some() {
            return Err(Mp4AdapterError::TruncatedFragment {
                offset: self.bytes_consumed,
            });
        }
        if self.delivery.awaiting_init() {
            return Err(Mp4AdapterError::MissingMoov);
        }
        self.file_info
            .as_ref()
            .ok_or(Mp4AdapterError::MissingMoov)?
            .check_av2_media()
    }

    fn peek_box_header(&self) -> Mp4AdapterResult<Option<(FourCC, usize, usize)>> {
        if self.buf.len() < 8 {
            return Ok(None);
        }
        // Probe only the header. The payload can arrive later, but a complete
        // malformed header must fail before committing bytes or notifying observers.
        let (header, body) = match BoxHeader::decode_prefix(&self.buf[..]) {
            Err(Mp4FormatError::Wire(WireCodecError::UnexpectedEof { .. })) => return Ok(None),
            result => result?,
        };
        let box_type = header.box_type;
        let header_size = self.buf.len() - body.len();
        let total_u64 = header.total_size().ok_or_else(|| {
            Mp4AdapterError::InvalidFragment(format!(
                "open-ended {box_type} box (size=0) is unsupported in live fMP4 streams"
            ))
        })?;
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
        mut sources: Option<&mut Vec<Option<SampleSource>>>,
    ) -> Mp4AdapterResult<()> {
        if box_type == FourCC::FTYP || box_type == FourCC::STYP {
            self.allow_optional_empty_mdat = false;
            let reinit_ftyp_allowed = box_type == FourCC::FTYP
                && self.file_info.is_some()
                && self.config.allow_reinit_moov;
            if self.pending_moof.is_some() && !reinit_ftyp_allowed {
                return Err(Mp4AdapterError::InvalidFragment(
                    "encountered ftyp/styp before fragment mdat".into(),
                ));
            }
            if box_type == FourCC::STYP {
                self.segment_base_ns = None;
            }
            let parsed = FileTypeBox::decode_exact(payload)?;
            self.delivery.check_brands(box_type, &parsed)?;
            if box_type == FourCC::FTYP || self.profile.is_none() {
                self.profile = Some(FileProfile::new(box_type, &parsed));
            }
            return Ok(());
        }

        if box_type == FourCC::MOOV {
            if let Some(info) = &self.file_info {
                info.check_av2_media()?;
            }
            if self.file_info.is_some() && !self.config.allow_reinit_moov {
                return Err(Mp4AdapterError::InvalidFragment(
                    "duplicate initialization moov box is disallowed by allow_reinit_moov=false"
                        .into(),
                ));
            }
            let moov = MovieBox::decode_exact(payload.clone())?;
            let profile = self.profile.unwrap_or_default();
            self.delivery.validate_movie(&moov)?;
            if matches!(self.delivery, Delivery::Cmaf | Delivery::Manifest { .. })
                && self.config.demux.include_video
            {
                validate_delivery_video(&moov, profile.cmaf)?;
            }
            let (mut tracks, file_info, startup_frames) =
                DemuxTracks::open_stream(&moov, &self.config.demux, profile)?;
            if self.delivery != Delivery::Continuous && self.config.demux.include_video {
                if file_info.video_codec.is_none() {
                    validate_delivery_video(&moov, false)?;
                }
                tracks.bind_av2_selection();
            }
            if self.config.demux.include_video
                && let Delivery::Manifest { codecs, .. } = self.delivery
            {
                codecs.validate_video(&moov, &file_info)?;
            }
            if self.tracks.timeline_committed() {
                tracks.align_timeline_with(&self.tracks);
            }
            tracks.bind_records(&moov, &payload, box_start, payload_start - box_start);
            if let Some(sources) = sources {
                sources.extend(tracks.startup_sources());
            }
            self.pending_moof = None;
            self.allow_optional_empty_mdat = false;
            self.segment_base_ns = None;
            self.pending_v0_emsgs.clear();
            self.diagnostics.init(&file_info);
            self.file_info = Some(file_info);
            self.tracks = tracks;
            if let Delivery::Manifest { init, .. } = &mut self.delivery {
                *init = ManifestInit::Current;
            }
            out.extend(startup_frames);
            return Ok(());
        }

        if matches!(box_type, FourCC::MOOF | FourCC::MDAT) && self.delivery.awaiting_init() {
            return Err(Mp4AdapterError::MissingMoov);
        }

        if box_type == FourCC::MOOF {
            self.allow_optional_empty_mdat = false;
            let info = self
                .file_info
                .as_mut()
                .ok_or(Mp4AdapterError::MissingMoov)?;
            if self.pending_moof.is_some() {
                return Err(Mp4AdapterError::InvalidFragment(
                    "encountered next moof before mdat for previous fragment".into(),
                ));
            }
            let moof = decode_moof(payload, self.config.max_samples_per_fragment)?;
            let (total_samples, total_bytes) = count_moof_samples_and_bytes(
                &moof,
                self.tracks.trex(),
                self.config.max_samples_per_fragment,
            )?;
            let pending =
                self.tracks
                    .prepare_fragment(&moof, box_start, info, &mut self.diagnostics)?;
            if let Some(tfdt_ns) = pending.tracks.first_tfdt_ns(&moof) {
                self.segment_base_ns.get_or_insert(tfdt_ns);
                if !self.pending_v0_emsgs.is_empty() {
                    let deferred = std::mem::take(&mut self.pending_v0_emsgs);
                    for emsg in deferred {
                        emit_emsg(emsg, Some(tfdt_ns), out, sources.as_deref_mut())?;
                    }
                }
            }
            if total_samples == 0 || total_bytes == 0 {
                self.tracks = pending.finish_empty();
                self.allow_optional_empty_mdat = true;
            } else {
                self.pending_moof = Some(pending);
            }
            return Ok(());
        }

        if box_type == FourCC::MDAT {
            let Some(pending) = self.pending_moof.take() else {
                if self.allow_optional_empty_mdat && payload.is_empty() {
                    self.allow_optional_empty_mdat = false;
                    return Ok(());
                }
                return Err(Mp4AdapterError::MissingMoof);
            };
            let info = self
                .file_info
                .as_mut()
                .expect("a pending fragment has initialization");
            let trace = sources.map(|sources| SampleTrace { box_start, sources });
            self.tracks = pending.decode_mdat(
                payload_start,
                payload,
                out,
                info,
                &mut self.diagnostics,
                trace,
            )?;
            return Ok(());
        }

        if box_type == FourCC::SIDX {
            let sidx = mp4_formats::boxes::SegmentIndexBox::decode_exact(payload)?;
            if sidx.timescale == 0 {
                return Err(Mp4AdapterError::InvalidFragment(
                    "sidx timescale must be non-zero".into(),
                ));
            }
            let base_ns = (u128::from(sidx.earliest_presentation_time)
                .saturating_mul(1_000_000_000)
                / u128::from(sidx.timescale))
            .min(u128::from(u64::MAX)) as u64;
            self.segment_base_ns = Some(base_ns);
            if !self.pending_v0_emsgs.is_empty() {
                let deferred = std::mem::take(&mut self.pending_v0_emsgs);
                for emsg in deferred {
                    emit_emsg(emsg, Some(base_ns), out, sources.as_deref_mut())?;
                }
            }
            return Ok(());
        }

        if box_type == FourCC::EMSG {
            let emsg = mp4_formats::boxes::EventMessageBox::decode_exact(payload)?;
            if emsg.timescale == 0 {
                return Err(Mp4AdapterError::InvalidFragment(
                    "emsg timescale must be non-zero".into(),
                ));
            }
            if emsg.full_header.version == 0 && self.segment_base_ns.is_none() {
                const MAX_PENDING_EMSGS: usize = 64;
                if self.pending_v0_emsgs.len() >= MAX_PENDING_EMSGS {
                    return Err(Mp4AdapterError::InvalidFragment(
                        "too many buffered emsg v0 boxes before moof/sidx".into(),
                    ));
                }
                self.pending_v0_emsgs.push(emsg);
                return Ok(());
            }
            let anchor = self.segment_base_ns;
            emit_emsg(emsg, anchor, out, sources)?;
            return Ok(());
        }

        // Auxiliary boxes (`free`, `skip`, `prft`, `mfra`, `uuid`, etc.) are skipped safely.
        Ok(())
    }
}

fn validate_delivery_video(moov: &MovieBox, allow_av2: bool) -> Mp4AdapterResult<()> {
    for track in &moov.tracks {
        if track.mdia.hdlr.handler_type != HandlerType::Video {
            continue;
        }
        for entry in &track.mdia.minf.stbl.stsd.entries {
            let format = match entry {
                SampleEntry::Encrypted { sinf, .. } => sinf.frma.data_format,
                _ => entry.format(),
            };
            if VvcSampleEntryKind::from_fourcc(format).is_some()
                || (!allow_av2 && Av2SampleEntryKind::from_fourcc(format).is_some())
            {
                return Err(Mp4AdapterError::UnsupportedCodec(format!(
                    "unsupported fMP4 video description {format} in track {}",
                    track.tkhd.track_id
                )));
            }
        }
    }
    Ok(())
}

fn emit_emsg(
    emsg: mp4_formats::boxes::EventMessageBox,
    segment_base_ns: Option<u64>,
    out: &mut Vec<MediaFrame>,
    sources: Option<&mut Vec<Option<SampleSource>>>,
) -> Mp4AdapterResult<()> {
    let timescale = u128::from(emsg.timescale);
    let raw_ns = u128::from(emsg.presentation_time).saturating_mul(1_000_000_000) / timescale;
    let ts_ns = if emsg.full_header.version == 0 {
        let base = u128::from(segment_base_ns.unwrap_or(0));
        base.saturating_add(raw_ns)
    } else {
        raw_ns
    };
    let duration_ns = (emsg.event_duration != u32::MAX).then(|| {
        (u128::from(emsg.event_duration).saturating_mul(1_000_000_000) / timescale)
            .min(u128::from(u64::MAX)) as u64
    });
    out.push(MediaFrame::Metadata {
        timestamp_nano: ts_ns.min(u128::from(u64::MAX)) as u64,
        metadata: Box::new(media_core::StreamMetadata {
            timed_event: Some(media_core::TimedStreamEvent {
                scheme_id_uri: emsg.scheme_id_uri,
                value: emsg.value,
                id: emsg.id,
                duration_ns,
                message_data: emsg.message_data,
            }),
            ..Default::default()
        }),
    });
    if let Some(sources) = sources {
        sources.push(None);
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
