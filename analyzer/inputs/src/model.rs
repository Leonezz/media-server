use std::{ops::Range, path::Path};

use crate::{
    AnalyzerResult, ByteSource, InputFormat, SessionBuilder, SessionOrigin, detect_format, ingest,
};
pub use analyzer_core::model::*;
use codec_aac::mpeg4_configuration::audio_specific_config::{
    AudioSpecificConfig, SpecificConfig, audio_object_type::AudioObjectType,
};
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
/// Shared with the HEVC reconstruction path, which reads the active SPS independently.
pub fn supports_hevc_preview_format(chroma_idc: u8, luma_depth: u8, chroma_depth: u8) -> bool {
    chroma_idc == 1 && luma_depth == chroma_depth && matches!(luma_depth, 8 | 10 | 12)
}

pub fn supports_aac_preview_profile(object_type: AudioObjectType) -> bool {
    object_type == AudioObjectType::AACLC
}

/// Mirror Symphonia's configuration checks without constructing a decoder during indexing.
pub fn aac_preview_limit(asc: &AudioSpecificConfig) -> Option<TrackCapabilityReason> {
    // An explicit SBR/PS wrapper can contain an AAC-LC core.
    if asc.extension_audio_object_type == AudioObjectType::SBR
        || !supports_aac_preview_profile(asc.audio_object_type)
    {
        return Some(crate::codecs::aac_profile());
    }
    // Configuration 0 requires a program config element, unsupported even for stereo.
    if !matches!(asc.channel_configuration, 1 | 2) {
        return Some(crate::codecs::aac_channels(asc.channel_configuration));
    }
    if matches!(&asc.specific_config, SpecificConfig::Ga(ga) if ga.frame_length_flag) {
        return Some(crate::codecs::aac_frame_length());
    }
    None
}

pub fn supports_opus_preview(mapping_family: u8) -> bool {
    mapping_family == 0
}
