//! A checked, immutable selection of linked backends. Each job obtains its own
//! cursors. A source declaration alone never makes a backend available.
use crate::display::{DisplayBackend, DisplayCursor};
use crate::prediction::PredictionTrace;
use analyzer_core::{
    AnalysisSession, CodecId, ExpansionError, FrameId, InspectView,
    presentation::{
        ActionKind, DecodeAction, DecodeActionId, DisplayEventId, PictureId, PictureOutput,
    },
};
use yams_diagnostics::{ContextError, Diagnostic, Reason, frame, reason};

use crate::{
    AudioDecoder, DecodeError, DecodeResult, DecodeState, DecodedAudioChunk, DecodedVideoFrame,
    FrameError, PredictionError, VideoDecoder,
};

/// Upper bound on track records in a cold reference scan or sample trace,
/// including intervening configuration, metadata and decoder read-ahead.
pub const MAX_ANALYSIS_RECORDS: usize = 512;

/// Identifies one preview inside a record. A display trigger can release
/// several pictures, so neither the record nor the action alone is a key.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Serialize,
    serde::Deserialize,
)]
pub enum VideoSelection {
    #[default]
    Default,
    Action(DecodeActionId),
    Picture(PictureId),
    Display(DisplayEventId),
}

impl From<Option<DecodeActionId>> for VideoSelection {
    fn from(action: Option<DecodeActionId>) -> Self {
        action.map_or(Self::Default, Self::Action)
    }
}

impl VideoSelection {
    /// A physical row previews its last display. Keep the event identity
    /// when a record-only decoder could pick a different picture.
    pub fn for_record(session: &AnalysisSession, record: FrameId) -> Self {
        let graph = session.presentation();
        if graph.has_display(record) == Some(false) {
            return Self::Default;
        }
        let mut displays = graph.displays_for_record(record);
        match (displays.next(), displays.next()) {
            (None, _) => graph
                .sole_reconstruction(record)
                .map_or(Self::Default, Self::Picture),
            (_, Some(second)) => Self::Display(displays.last().unwrap_or(second).id),
            (Some(only), None)
                if graph
                    .action(only.trigger)
                    .is_some_and(|a| a.display != Some(only.id)) =>
            {
                Self::Display(only.id)
            }
            _ => Self::Default,
        }
    }

    /// The owner of the requested syntax. A redisplay is owned by its
    /// trigger, and a reconstruction is owned by its original producer.
    pub fn action(self, s: &AnalysisSession) -> Option<DecodeActionId> {
        let graph = s.presentation();
        match self {
            Self::Default => None,
            Self::Action(id) => Some(id),
            Self::Picture(id) => Some(graph.picture(id)?.producer),
            Self::Display(id) => Some(graph.display(id)?.trigger),
        }
    }

    pub fn belongs_to(self, session: &AnalysisSession, record: FrameId) -> bool {
        match self {
            Self::Default => session.frame(record).is_some(),
            _ => self
                .action(session)
                .and_then(|a| session.presentation().action(a))
                .is_some_and(|a| a.record == record),
        }
    }

    /// The reconstruction that supplies pixels and reference lists. Its
    /// identity can differ from the syntax owner of the display.
    pub fn producer(self, session: &AnalysisSession, record: FrameId) -> Option<&DecodeAction> {
        if !self.belongs_to(session, record) {
            return None;
        }
        let graph = session.presentation();
        let display = match self {
            Self::Display(id) => graph.display(id)?,
            Self::Picture(id) => return graph.action(graph.picture(id)?.producer),
            Self::Action(id) => {
                let action = graph.action(id)?;
                match action.kind {
                    ActionKind::Reconstruct(_) => return Some(action),
                    _ => graph.display(action.display?)?,
                }
            }
            Self::Default => match graph.displays_for_record(record).last() {
                Some(display) => display,
                None => {
                    return graph
                        .action(graph.picture(graph.sole_reconstruction(record)?)?.producer);
                }
            },
        };
        graph.action(graph.picture(display.target.ok()?)?.producer)
    }

    /// A record-only path can safely identify an explicit occurrence only
    /// when it is the sole, direct display of its trigger.
    pub fn is_record_preview(self, session: &AnalysisSession, record: FrameId) -> bool {
        let graph = session.presentation();
        if !self.belongs_to(session, record) || graph.has_display(record) == Some(false) {
            return false;
        }
        let mut events = graph.displays_for_record(record);
        let Some(event) = events.next() else {
            return self == Self::Default && graph.uses_record_presentation(record);
        };
        (self == Self::Default || self == Self::Display(event.id))
            && event.target.is_ok()
            && events.next().is_none()
            && graph
                .action(event.trigger)
                .is_some_and(|a| a.display == Some(event.id))
    }

    fn purpose(self, s: &AnalysisSession, id: FrameId) -> Result<DecodePurpose, SelectionError> {
        if self == Self::Default {
            return Ok(DecodePurpose::Preview(None));
        }
        let graph = s.presentation();
        let action = self
            .action(s)
            .and_then(|a| graph.action(a))
            .filter(|a| a.record == id)
            .ok_or(SelectionError::Foreign)?;
        // An action that produces a hidden picture may also release other
        // pictures. Only an explicit display can select those occurrences.
        if !matches!(self, Self::Display(_))
            && let ActionKind::Reconstruct(picture) = action.kind
            && graph
                .picture(picture)
                .is_some_and(|p| p.output == PictureOutput::Hidden)
        {
            return Err(SelectionError::Hidden);
        }
        match self {
            Self::Picture(picture) => {
                if action.kind != ActionKind::Reconstruct(picture) {
                    return Err(SelectionError::Foreign);
                }
                Ok(DecodePurpose::Picture(picture))
            }
            Self::Display(display) => Ok(DecodePurpose::Display(display)),
            Self::Action(_) if matches!(action.kind, ActionKind::Configure(_)) => {
                Err(SelectionError::Configuration)
            }
            Self::Action(_) => Ok(DecodePurpose::Preview(Some(action.id))),
            Self::Default => unreachable!(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum SelectionError {
    #[error("The selected video entity does not belong to this record")]
    Foreign,
    #[error("Hidden picture has no preview. Select a display event instead")]
    Hidden,
    #[error("A configuration update does not reconstruct or display a picture")]
    Configuration,
}

impl Diagnostic for SelectionError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Foreign => reason!("video.selection.foreign"),
            Self::Hidden => reason!("video.selection.hidden"),
            Self::Configuration => reason!("video.selection.configuration"),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodePurpose {
    Thumbnail,
    /// None selects the default display for the record.
    Preview(Option<DecodeActionId>),
    /// A specific output occurrence, addressed at its trigger record.
    Display(DisplayEventId),
    /// A reconstruction, addressed at its producer without assuming output.
    Picture(PictureId),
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
    /// Leaf geometry, quantization and spatial motion before refinement.
    CodingUnits,
    /// AV2 luma partitions, segment-adjusted QIndex and local slot references.
    Av2Blocks,
    /// Independently coded regions and samples with no reference pictures.
    Intra,
    /// List-indexed motion cells and recursive sample dependencies.
    MotionGrid,
    /// Native coding regions, direct sample reads and picture slot usage.
    Regions,
}

impl VideoProbes {
    /// The interactive comparison overlay also needs prediction lookups.
    pub fn supports_references(self) -> bool {
        matches!(self, Self::MotionGrid | Self::Regions)
    }

    /// Direct selected references can be measured without a sample trace.
    pub fn supports_reference_scan(self) -> bool {
        matches!(
            self,
            Self::MotionGrid | Self::Regions | Self::Av2Blocks | Self::CodingUnits
        )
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
pub struct AudioProvider {
    /// Set when this decoder renders just one independent programme. Other
    /// indexed substreams remain available to the bitstream inspector.
    pub independent_substream: Option<u8>,
    pub inspect_unit: Option<UnitInspector>,
    pub codec: CodecId,
    pub create: fn() -> Box<dyn AudioDecoder + Send>,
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
    #[error("No video decoder for {0}")]
    Video(String),
}
impl Diagnostic for MissingBackend {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Audio => reason!("audio.unsupported"),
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
            MissingBackend::Audio => None,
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

    /// Resolve the selected entity against this snapshot before touching
    /// decoder state. A foreign selection cannot fall back to the record.
    pub fn decode_selection(
        &mut self,
        s: &AnalysisSession,
        id: FrameId,
        selection: impl Into<VideoSelection>,
        cancelled: impl FnMut() -> bool,
    ) -> DecodeState {
        let purpose = match selection.into().purpose(s, id) {
            Ok(purpose) => purpose,
            Err(error) => {
                let context = frame!("decode.video", frame_id = id.0, stage = "select")
                    .with_reason(error.diagnostic());
                return DecodeState::Undecodable {
                    missing_prereq: FrameError::new(
                        id,
                        "select",
                        error.to_string(),
                        ContextError::with_frame(error, context),
                    ),
                    nearest_keyframe: None,
                };
            }
        };
        self.decode(s, id, purpose, cancelled).0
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
pub struct AudioCursor {
    playback: Playback,
    backend: Option<(CodecId, Box<dyn AudioDecoder + Send>)>,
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
            let issue = MissingBackend::Audio;
            let f = frame!(
                "decode.audio",
                frame_id = id.0,
                track_id = media.track_id.0,
                stage = "audio.select"
            )
            .with_reason(issue.diagnostic());
            return Err(DecodeError::UnsupportedTrack(FrameError::new(
                id,
                "audio.select",
                issue.to_string(),
                ContextError::with_frame(issue, f),
            )));
        };
        let codec = provider.codec;
        if self.backend.as_ref().is_some_and(|(key, _)| *key != codec) {
            self.backend = None;
        }
        let (_, decoder) = self
            .backend
            .get_or_insert_with(|| (codec, (provider.create)()));
        let result = decoder.decode_request(s, id, purpose, cancelled);
        if cancelled() {
            self.backend = None;
            return Err(DecodeError::Cancelled);
        }
        if result.is_err() {
            self.backend = None;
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
        independent_substream: None,
        inspect_unit: None,
        codec: CODEC,
        create: || panic!("factory must not run at registration"),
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
