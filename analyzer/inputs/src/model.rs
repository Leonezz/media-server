use std::{ops::Range, path::Path};

use crate::{
    AnalyzerResult, ByteSource, InputFormat, SessionBuilder, SessionOrigin, detect_format, ingest,
};
pub use analyzer_core::model::*;
use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use tokio_util::bytes::Bytes;

/// Static composition of the built-in recording readers.
#[derive(Debug, Default, Clone, Copy)]
pub struct Inputs;

impl Inputs {
    /// Open and index a media recording or capture from disk via `memmap2`.
    pub fn open_file(path: impl AsRef<Path>) -> AnalyzerResult<AnalysisSession> {
        let path = path.as_ref();
        let source = ByteSource::from_file(path)?;
        let format = detect_format(source.as_slice(), Some(path));
        Self::from_source(source, format)
    }

    /// Analyze an in-memory buffer.
    pub fn from_bytes(
        name: impl Into<String>,
        bytes: Bytes,
        hint_path: Option<&Path>,
    ) -> AnalyzerResult<AnalysisSession> {
        let source = ByteSource::from_bytes(name, bytes);
        let format = detect_format(source.as_slice(), hint_path);
        Self::from_source(source, format)
    }

    pub fn from_source(source: ByteSource, format: InputFormat) -> AnalyzerResult<AnalysisSession> {
        RecordingOptions::default().index_source(source, format)
    }

    /// Construct a complete [`AnalysisSession`] from pre-assembled tracks, frames, packets, and
    /// signaling (used by both offline ingesters and [`analyzer_live`] incremental accumulators).
    #[allow(clippy::too_many_arguments)]
    pub fn from_assembled(
        source: ByteSource,
        format: InputFormat,
        container_header_range: Option<Range<usize>>,
        tracks: Vec<MediaTrack>,
        frames: Vec<MediaFrame>,
        sub_units: Vec<SubUnit>,
        packets: Vec<PacketRecord>,
        signaling: Vec<SignalingEvent>,
    ) -> AnalyzerResult<AnalysisSession> {
        SessionBuilder::new(format, SessionOrigin::LiveTransport).finish(
            source,
            ingest::IngestDraft {
                container_header_range,
                tracks,
                frames: frames.into(),
                sub_units: sub_units.into(),
                packets: packets.into(),
                signaling: signaling.into(),
                ..Default::default()
            },
        )
    }
}

/// Immutable choices for a new recording index. The physical recording,
/// its record IDs and OBU ranges are independent of the selected layer set.
/// Each build owns a fresh source identity and new codec state.
#[derive(Debug, Default, Clone, Copy)]
pub struct RecordingOptions {
    pub(crate) av1: Option<(TrackId, codec_av1::seq::Av1OperatingPointIndex)>,
}

impl RecordingOptions {
    /// Apply this index to every sequence of the selected AV1 track.
    /// Other tracks and unselected recordings retain their complete graph.
    pub fn with_av1_operating_point(
        self,
        track: TrackId,
        index: codec_av1::seq::Av1OperatingPointIndex,
    ) -> Self {
        Self {
            av1: Some((track, index)),
        }
    }

    pub fn index_source(
        self,
        source: ByteSource,
        format: InputFormat,
    ) -> AnalyzerResult<AnalysisSession> {
        let draft = ingest::ingest_source(&source, format)?;
        self.finish(source, format, draft, &mut ())
    }

    pub(crate) fn builder(self, format: InputFormat) -> SessionBuilder {
        SessionBuilder::with_analyzers(
            format,
            SessionOrigin::Recording,
            crate::index::analyzers_for(self),
        )
    }

    /// Index records already demuxed by the host, including local playlists.
    pub fn finish(
        self,
        source: ByteSource,
        format: InputFormat,
        draft: ingest::IngestDraft,
        observer: &mut dyn crate::IndexObserver,
    ) -> AnalyzerResult<AnalysisSession> {
        let session = self
            .builder(format)
            .finish_observed(source, draft, observer)?;
        self.checked(session)
    }

    // A progressive reader can see an incomplete prefix before the
    // requested track or its first sequence header has arrived.
    pub(crate) fn ready(self, session: &AnalysisSession) -> bool {
        self.av1.is_none_or(|(track, index)| {
            ingest::av1::selected_operating_point(session, track) == Some(index)
        })
    }

    pub(crate) fn checked(self, session: AnalysisSession) -> AnalyzerResult<AnalysisSession> {
        if let Some((track, _)) = self.av1
            && !self.ready(&session)
        {
            return Err(crate::AnalyzerError::MissingVideoConfiguration { track: track.0 });
        }
        Ok(session)
    }
}

/// Use the same checked configuration as the optional decoder. Indexing
/// compressed samples and resolving their syntax never installs a decoder.
pub fn aac_preview_limit(asc: &AudioSpecificConfig) -> Option<TrackCapabilityReason> {
    use codec_aac::raw_data_block::{LcConfig, LcConfigError};
    LcConfig::try_from(asc).err().map(|error| match error {
        LcConfigError::Profile => crate::codecs::aac_profile(),
        LcConfigError::Channels(channels) => crate::codecs::aac_channels(channels),
        LcConfigError::SampleRate => crate::codecs::aac_sample_rate(),
        LcConfigError::CoreCoder => crate::codecs::aac_core_coder(),
    })
}
