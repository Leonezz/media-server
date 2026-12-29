//! A checked, immutable selection of linked backends. Each job obtains its own
//! cursors. A source declaration alone never makes a backend available.
use crate::display::{DisplayBackend, DisplayCursor};
use crate::prediction::PredictionTrace;
use analyzer_core::{AnalysisSession, CodecId, ExpansionError, FrameId, InspectView, MediaFrame};
use yams_diagnostics::{ContextError, Diagnostic, Reason, frame, reason};

use crate::{
    AudioDecoder, DecodeError, DecodeResult, DecodeState, DecodedAudioChunk, DecodedVideoFrame,
    FrameError, PredictionError, VideoDecoder,
};

/// Upper bound on track records in a cold reference scan or sample trace,
/// including intervening configuration, metadata and decoder read-ahead.
pub const MAX_ANALYSIS_RECORDS: usize = 512;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DecodePurpose {
    Thumbnail,
    /// None selects the default display for the record.
    Preview(Option<analyzer_core::presentation::DecodeActionId>),
    Analysis,
}

pub trait VideoBackend: Send {
    /// A scan reports the actual blocking prerequisite independently of the
    /// requested picture. Cancellation must not be reported as a bad reference.
    fn decode(
        &mut self,
        s: &AnalysisSession,
        id: FrameId,
        purpose: DecodePurpose,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> (DecodeState, Option<FrameId>);

    /// A provider with picture-level reference evidence can scan hidden
    /// reconstructions without ever turning them into preview frames.
    fn scan_pictures(
        &mut self,
        _s: &AnalysisSession,
        _id: FrameId,
        _cancelled: &mut dyn FnMut() -> bool,
    ) -> Option<crate::regions::PictureUses> {
        None
    }

    fn supports_thumbnail(&self, _s: &AnalysisSession, _id: FrameId) -> bool {
        true
    }

    fn trace_prediction(
        &mut self,
        _s: &AnalysisSession,
        _id: FrameId,
        _expected: &DecodedVideoFrame,
        _point: crate::prediction::TracePoint,
        _cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<PredictionTrace, PredictionError> {
        Err("This decoder does not expose prediction probes".into())
    }
}

/// Restore the codec state on a private cursor and inspect one physical
/// unit. A byte focus is local to that unit. A group focus follows a field
/// across records without assuming matching byte offsets.
pub type UnitInspector = fn(
    &AnalysisSession,
    &analyzer_core::SubUnit,
    Option<analyzer_core::inspect::InspectFocus>,
    &mut dyn FnMut() -> bool,
) -> Result<analyzer_core::InspectView, FrameError>;

#[derive(Debug, thiserror::Error)]
pub enum UnitPageError {
    #[error("could not inspect the coded unit")]
    Read(#[source] FrameError),
    #[error("could not attach unit syntax")]
    Expand(#[source] ExpansionError),
}

/// Reconstruct and attach one contextual page without mutating the original
/// view. Cancellation wins even when replay encountered an earlier error.
pub fn read_unit_page(
    session: &AnalysisSession,
    view: &InspectView,
    region: analyzer_core::inspect::UnitRegion,
    inspect: impl FnOnce(
        &AnalysisSession,
        &analyzer_core::SubUnit,
        Option<analyzer_core::inspect::InspectFocus>,
        &mut dyn FnMut() -> bool,
    ) -> Result<InspectView, FrameError>,
    focus: Option<analyzer_core::inspect::InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<Option<InspectView>, UnitPageError> {
    if cancelled() {
        return Ok(None);
    }
    let unit = session
        .sub_unit(region.unit)
        .ok_or(UnitPageError::Expand(ExpansionError::NoMatch))?;
    let detail = inspect(session, unit, focus, cancelled).map_err(UnitPageError::Read);
    if cancelled() {
        return Ok(None);
    }
    view.with_unit_page(session, region, detail?)
        .map(Some)
        .map_err(UnitPageError::Expand)
}

/// Evidence a backend can request independently of preview. A particular
/// picture may still exceed its budget or be missing a prerequisite.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoProbes {
    PreviewOnly,
    /// Independently coded regions and samples with no reference pictures.
    Intra,
    /// List-indexed motion cells and recursive sample dependencies.
    MotionGrid,
    /// Native coding regions, direct sample reads and picture slot usage.
    Regions,
}

impl VideoProbes {
    pub fn supports_references(self) -> bool {
        matches!(self, Self::MotionGrid | Self::Regions)
    }
}

pub struct VideoProvider {
    pub probes: VideoProbes,
    pub inspect_unit: Option<UnitInspector>,
    /// Reject only configurations known to be unsupported from indexed
    /// headers. Missing or damaged input still needs a real decode diagnostic.
    pub accepts_configuration: Option<fn(&AnalysisSession, &analyzer_core::MediaFrame) -> bool>,
    pub codec: CodecId,
    pub create: fn() -> Box<dyn VideoBackend>,
}
/// A programme is scoped to the selected track, independent of the
/// requested analysis detail. The codec validates its own ID range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum AudioProgram {
    Independent(u8),
    Complete(u8),
}

impl AudioProgram {
    pub const fn id(self) -> u8 {
        match self {
            Self::Independent(id) | Self::Complete(id) => id,
        }
    }
}

pub type AudioBackend = Box<dyn AudioDecoder + Send>;

/// Only a selectable provider accepts a programme. An explicit choice
/// can never be silently ignored by a fixed decoder.
pub enum AudioFactory {
    Fixed(fn() -> AudioBackend),
    /// A fixed decoder with an independent, opt-in listening backend.
    Concealable {
        create: fn() -> AudioBackend,
        playout: fn() -> Box<dyn crate::AudioPlayout>,
    },
    Programs {
        default: AudioProgram,
        create: fn(AudioProgram, &MediaFrame) -> DecodeResult<AudioBackend>,
    },
}

pub struct AudioProvider {
    pub inspect_unit: Option<UnitInspector>,
    pub codec: CodecId,
    pub factory: AudioFactory,
}

impl AudioProvider {
    pub fn default_program(&self) -> Option<AudioProgram> {
        match self.factory {
            AudioFactory::Fixed(_) | AudioFactory::Concealable { .. } => None,
            AudioFactory::Programs { default, .. } => Some(default),
        }
    }

    fn create(
        &self,
        program: Option<AudioProgram>,
        frame: &MediaFrame,
    ) -> DecodeResult<AudioBackend> {
        match (&self.factory, program) {
            (AudioFactory::Fixed(create) | AudioFactory::Concealable { create, .. }, None) => {
                Ok(create())
            }
            (AudioFactory::Fixed(_) | AudioFactory::Concealable { .. }, Some(program)) => {
                Err(MissingBackend::Program(program.id()).audio_error(frame))
            }
            (AudioFactory::Programs { create, default }, requested) => {
                create(requested.unwrap_or(*default), frame)
            }
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("Conflicting playback providers for {0:?}")]
pub struct DuplicateProvider(pub CodecId);

#[derive(Clone, Copy, Default)]
pub struct Playback {
    videos: &'static [VideoProvider],
    audios: &'static [AudioProvider],
    display: Option<fn() -> Box<dyn DisplayBackend>>,
}

impl Playback {
    pub fn try_new(
        videos: &'static [VideoProvider],
        audios: &'static [AudioProvider],
    ) -> Result<Self, DuplicateProvider> {
        let ids = videos
            .iter()
            .map(|p| p.codec)
            .chain(audios.iter().map(|p| p.codec));
        for (i, id) in ids.clone().enumerate() {
            if ids.clone().take(i).any(|prev| prev == id) {
                return Err(DuplicateProvider(id));
            }
        }
        Ok(Self {
            videos,
            audios,
            display: None,
        })
    }

    /// The host may supply an independent renderer. It cannot register a
    /// reconstruction backend or change the evidence available to an inspector.
    pub fn with_display(mut self, create: fn() -> Box<dyn DisplayBackend>) -> Self {
        self.display = Some(create);
        self
    }

    pub fn display(self) -> DisplayCursor {
        DisplayCursor::new(self.display)
    }

    /// Whether the host supplied any reconstruction backends at all.
    pub fn is_empty(self) -> bool {
        self.videos.is_empty() && self.audios.is_empty()
    }

    /// Only reconstruction providers participate in native picture reuse.
    /// Display surfaces never enter the reconstruction cache.
    pub fn same_set(self, other: Self) -> bool {
        std::ptr::eq(self.videos, other.videos) && std::ptr::eq(self.audios, other.audios)
    }

    pub fn video(self) -> VideoCursor {
        VideoCursor {
            playback: self,
            backend: None,
        }
    }
    pub fn audio(self) -> AudioCursor {
        AudioCursor {
            playback: self,
            program: None,
            backend: None,
        }
    }
    /// Native preview requires compatible active descriptions and an installed
    /// reconstruction provider. An optional display renderer is checked per
    /// record and cannot confer a track-wide capability.
    pub fn can_preview(self, session: &AnalysisSession, id: analyzer_core::TrackId) -> bool {
        let Some(track) = session.track(id) else {
            return false;
        };
        if session
            .track_capabilities(id)
            .is_some_and(|c| !c.indexed || !c.preview_compatible)
        {
            return false;
        }
        let Some(id) = track.codec.id() else {
            return false;
        };
        match track.kind {
            analyzer_core::TrackKind::Audio => self.audio_provider(id).is_some(),
            analyzer_core::TrackKind::Video => self.video_provider(id).is_some(),
            _ => false,
        }
    }
    pub fn video_provider(self, codec: CodecId) -> Option<&'static VideoProvider> {
        self.videos.iter().find(|p| p.codec == codec)
    }
    /// Probe families describe a decoder, even when the selected picture
    /// happens to contain no inter prediction.
    pub fn video_probes(self, session: &AnalysisSession, id: FrameId) -> Option<VideoProbes> {
        let codec = session.frame(id)?.codec.id()?;
        Some(self.video_provider(codec)?.probes)
    }

    pub fn unit_inspector(
        self,
        s: &AnalysisSession,
        id: analyzer_core::SubUnitId,
    ) -> Option<UnitInspector> {
        let unit = s.sub_unit(id)?;
        let frame = s.frame(unit.frame_id)?;
        let codec = frame.codec.id()?;
        if frame.kind == analyzer_core::FrameKind::Audio {
            // PES and Opus transport headers can share a record with the
            // coded audio. Their inspectors belong to the container.
            if s.syntax_profile(unit.inspect_target).scope
                != analyzer_core::inspect::SyntaxScope::Codec
            {
                return None;
            }
            return self.audio_provider(codec)?.inspect_unit;
        }
        let inspect = self.video_provider(codec)?.inspect_unit?;
        // An action or a validated slice establishes the producing unit.
        // Neither producer can claim an unrelated child of the same record.
        let coded = match s.presentation().action_for_unit(id) {
            Some(action) => !matches!(
                action.kind,
                analyzer_core::presentation::ActionKind::Configure(_)
            ),
            None => s
                .picture_references(frame.id)
                .is_some_and(|picture| picture.slices.iter().any(|slice| slice.sub_unit_id == id)),
        };
        coded.then_some(inspect)
    }
    pub fn audio_provider(self, codec: CodecId) -> Option<&'static AudioProvider> {
        self.audios.iter().find(|p| p.codec == codec)
    }
}

#[derive(Debug, thiserror::Error)]
enum MissingBackend {
    #[error("No audio decoder for this codec")]
    Audio,
    #[error("This audio codec does not support programme selection (requested ID {0})")]
    Program(u8),
    #[error("No video decoder for {0}")]
    Video(String),
}
impl Diagnostic for MissingBackend {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Audio => reason!("audio.unsupported"),
            Self::Program(id) => reason!("audio.program_unsupported", id = *id),
            Self::Video(_) => reason!("video.unsupported"),
        })
    }
}

#[derive(Debug, thiserror::Error)]
#[error("Picture analysis replay limit exceeded")]
struct ReplayLimit;

impl Diagnostic for ReplayLimit {
    fn diagnostic(&self) -> Option<Reason> {
        Some(reason!(
            "video.replay_limit",
            records = MAX_ANALYSIS_RECORDS
        ))
    }
}

impl FrameError {
    /// A range can start inside the window and finish in a later record.
    /// Callers must be able to distinguish that limit from decoder failure.
    #[track_caller]
    pub fn replay_limit(id: FrameId) -> Self {
        let stage = "picture.seek";
        let context =
            frame!("decode.video", frame_id = id.0, stage).with_reason(ReplayLimit.diagnostic());
        Self::new(
            id,
            stage,
            ReplayLimit.to_string(),
            ContextError::with_frame(ReplayLimit, context),
        )
    }

    pub fn is_replay_limit(&self) -> bool {
        yams_diagnostics::find_source::<ReplayLimit>(self).is_some()
    }

    /// A missing provider is an installation capability, not a corrupt picture.
    pub fn unavailable_codec(&self) -> Option<&str> {
        match yams_diagnostics::find_source::<MissingBackend>(self)? {
            MissingBackend::Video(name) => Some(name.as_str()),
            MissingBackend::Audio | MissingBackend::Program(_) => None,
        }
    }
}

pub struct VideoCursor {
    playback: Playback,
    backend: Option<(CodecId, Box<dyn VideoBackend>)>,
}

impl VideoCursor {
    pub fn playback(&self) -> Playback {
        self.playback
    }
    fn select(
        &mut self,
        s: &AnalysisSession,
        id: FrameId,
    ) -> Option<&mut (dyn VideoBackend + 'static)> {
        let codec = s.frame(id)?.codec.id()?;
        if self.backend.as_ref().is_none_or(|(key, _)| *key != codec) {
            let provider = self.playback.video_provider(codec)?;
            self.backend = Some((codec, (provider.create)()));
        }
        self.backend.as_mut().map(|(_, b)| b.as_mut())
    }

    fn decode(
        &mut self,
        s: &AnalysisSession,
        id: FrameId,
        purpose: DecodePurpose,
        mut cancelled: impl FnMut() -> bool,
    ) -> (DecodeState, Option<FrameId>) {
        if let Some(b) = self.select(s, id) {
            return b.decode(s, id, purpose, &mut cancelled);
        }
        let name = s
            .frame(id)
            .and_then(|f| f.codec.id().map(|_| f.codec.short_name()))
            .unwrap_or("unknown codec")
            .to_owned();
        let issue = MissingBackend::Video(name);
        let f = frame!("decode.video", frame_id = id.0, stage = "select")
            .with_reason(issue.diagnostic());
        let error = FrameError::new(
            id,
            "select",
            issue.to_string(),
            ContextError::with_frame(issue, f),
        );
        (
            DecodeState::Undecodable {
                missing_prereq: error,
                nearest_keyframe: None,
            },
            None,
        )
    }
    pub fn decode_cancellable(
        &mut self,
        s: &AnalysisSession,
        id: FrameId,
        cancelled: impl FnMut() -> bool,
    ) -> DecodeState {
        self.decode_selection(s, id, None, cancelled)
    }

    /// Select an explicit action in a record containing more than one picture.
    pub fn decode_selection(
        &mut self,
        s: &AnalysisSession,
        id: FrameId,
        action: Option<analyzer_core::presentation::DecodeActionId>,
        cancelled: impl FnMut() -> bool,
    ) -> DecodeState {
        self.decode(s, id, DecodePurpose::Preview(action), cancelled)
            .0
    }
    pub fn decode_for_scan(
        &mut self,
        s: &AnalysisSession,
        id: FrameId,
        cancelled: impl FnMut() -> bool,
    ) -> (DecodeState, Option<FrameId>) {
        self.decode(s, id, DecodePurpose::Analysis, cancelled)
    }
    pub fn scan_pictures(
        &mut self,
        s: &AnalysisSession,
        id: FrameId,
        mut cancelled: impl FnMut() -> bool,
    ) -> Option<crate::regions::PictureUses> {
        self.select(s, id)?.scan_pictures(s, id, &mut cancelled)
    }

    pub fn supports_thumbnail(&mut self, s: &AnalysisSession, id: FrameId) -> bool {
        s.presentation().has_display(id) != Some(false)
            && self
                .select(s, id)
                .is_some_and(|b| b.supports_thumbnail(s, id))
    }
    pub fn decode_thumbnail(
        &mut self,
        s: &AnalysisSession,
        id: FrameId,
        cancelled: impl FnMut() -> bool,
    ) -> DecodeState {
        self.decode(s, id, DecodePurpose::Thumbnail, cancelled).0
    }
    pub fn trace_prediction(
        &mut self,
        s: &AnalysisSession,
        id: FrameId,
        expected: &DecodedVideoFrame,
        point: impl Into<crate::prediction::TracePoint>,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<PredictionTrace, PredictionError> {
        self.select(s, id)
            .ok_or("No decoder for this prediction")?
            .trace_prediction(s, id, expected, point.into(), &mut cancelled)
    }
}
impl VideoDecoder for VideoCursor {
    fn decode_frame(&mut self, s: &AnalysisSession, id: FrameId) -> DecodeState {
        self.decode_cancellable(s, id, || false)
    }
}
impl MissingBackend {
    #[track_caller]
    fn audio_error(self, media: &MediaFrame) -> DecodeError {
        let context = frame!(
            "decode.audio",
            frame_id = media.id.0,
            track_id = media.track_id.0,
            stage = "audio.select"
        )
        .with_reason(self.diagnostic());
        DecodeError::UnsupportedTrack(FrameError::new(
            media.id,
            "audio.select",
            self.to_string(),
            ContextError::with_frame(self, context),
        ))
    }
}

pub struct AudioCursor {
    playback: Playback,
    program: Option<AudioProgram>,
    backend: Option<(CodecId, AudioBackend)>,
}

impl AudioCursor {
    /// A changed selection starts a new history even at the same record.
    pub fn select_program(&mut self, program: Option<AudioProgram>) {
        if self.program != program {
            self.backend = None;
            self.program = program;
        }
    }

    pub fn program(&self) -> Option<AudioProgram> {
        self.program
    }

    /// A private cursor for a duration probe or a discontinuous replay.
    pub fn fresh(&self) -> Self {
        Self {
            playback: self.playback,
            program: self.program,
            backend: None,
        }
    }

    /// The factory and the measurement cursor never share mutable state.
    /// An explicit programme cannot be played by a fixed provider.
    pub fn playout_factory(&self, codec: CodecId) -> Option<fn() -> Box<dyn crate::AudioPlayout>> {
        match (&self.provider(codec)?.factory, self.program) {
            (AudioFactory::Concealable { playout, .. }, None) => Some(*playout),
            _ => None,
        }
    }

    pub fn provider(&self, codec: CodecId) -> Option<&'static AudioProvider> {
        self.playback.audio_provider(codec)
    }
}

impl AudioDecoder for AudioCursor {
    fn decode_request(
        &mut self,
        s: &AnalysisSession,
        id: FrameId,
        purpose: crate::AudioPurpose,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> DecodeResult<DecodedAudioChunk> {
        if cancelled() {
            self.backend = None;
            return Err(DecodeError::Cancelled);
        }
        let Some(media) = s.frame(id) else {
            self.backend = None;
            return Err(DecodeError::FrameNotFound(id.0));
        };
        let Some(provider) = media
            .codec
            .id()
            .and_then(|key| self.playback.audio_provider(key))
        else {
            self.backend = None;
            return Err(MissingBackend::Audio.audio_error(media));
        };
        let codec = provider.codec;
        let mut decoder = match self.backend.take() {
            Some((key, decoder)) if key == codec => decoder,
            _ => provider.create(self.program, media)?,
        };
        let result = decoder.decode_request(s, id, purpose, cancelled);
        if cancelled() {
            return Err(DecodeError::Cancelled);
        }
        if result.is_ok() {
            self.backend = Some((codec, decoder));
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const CODEC: CodecId = CodecId::literal("example");
    const VIDEO: VideoProvider = VideoProvider {
        probes: VideoProbes::PreviewOnly,
        inspect_unit: None,
        accepts_configuration: None,
        codec: CODEC,
        create: || panic!("factory must not run at registration"),
    };
    const AUDIO: AudioProvider = AudioProvider {
        inspect_unit: None,
        codec: CODEC,
        factory: AudioFactory::Fixed(|| panic!("factory must not run at registration")),
    };
    #[test]
    fn installation_checks_ownership_without_allocating_decoders() {
        assert!(Playback::default().is_empty());
        assert!(!Playback::try_new(&[VIDEO], &[]).unwrap().is_empty());
        assert!(Playback::default().video_provider(CODEC).is_none());
        assert!(
            Playback::try_new(&[VIDEO], &[])
                .unwrap()
                .video_provider(CODEC)
                .is_some()
        );
        assert_eq!(
            Playback::try_new(&[VIDEO, VIDEO], &[]).err(),
            Some(DuplicateProvider(CODEC))
        );
        assert_eq!(
            Playback::try_new(&[VIDEO], &[AUDIO]).err(),
            Some(DuplicateProvider(CODEC))
        );
        assert_eq!(
            Playback::try_new(&[], &[AUDIO, AUDIO]).err(),
            Some(DuplicateProvider(CODEC))
        );
    }
}
