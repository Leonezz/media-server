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
        let draft = ingest::ingest_source(&source, format)?;
        SessionBuilder::new(format, SessionOrigin::Recording).finish(source, draft)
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

/// Use the same checked configuration as the optional decoder. Indexing
/// compressed samples and resolving their syntax never installs a decoder.
pub fn aac_preview_limit(asc: &AudioSpecificConfig) -> Option<TrackCapabilityReason> {
    use codec_aac::raw_data_block::{AacCoreConfig, AacCoreConfigError};
    AacCoreConfig::try_from(asc).err().map(|error| match error {
        AacCoreConfigError::Profile => crate::codecs::aac_profile(),
        AacCoreConfigError::Channels(channels) => crate::codecs::aac_channels(channels),
        AacCoreConfigError::SampleRate => crate::codecs::aac_sample_rate(),
        AacCoreConfigError::CoreCoder => crate::codecs::aac_core_coder(),
        AacCoreConfigError::ErrorProtection => crate::codecs::aac_error_protection(),
        AacCoreConfigError::LowDelaySbr => crate::codecs::aac_ld_sbr(),
        AacCoreConfigError::LowDelaySurround => crate::codecs::aac_ld_mps(),
        AacCoreConfigError::EldExtension => crate::codecs::aac_eld_extension(),
    })
}
