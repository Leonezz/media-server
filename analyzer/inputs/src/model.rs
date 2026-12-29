use std::{ops::Range, path::Path};

use crate::{
    AnalyzerResult, ByteSource, InputFormat, SessionBuilder, SessionOrigin, detect_format, ingest,
};
pub use analyzer_core::model::*;
use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
pub use codec_av2::assembly::Av2OperatingPoint;
pub use codec_vvc::access::VvcOperatingPoint;
use tokio_util::bytes::Bytes;

/// Recording-reader options shared by file, memory and cancellable opens.
/// An absent VVC selection leaves §8.1.1 OPI and VPS defaults in force.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct InputOptions {
    vvc_operating_point: Option<VvcOperatingPoint>,
    av2_operating_point: Option<Av2OperatingPoint>,
    av2_complete_stream: bool,
}

impl InputOptions {
    /// Select one AV2 operating point without changing physical record identifiers.
    pub fn with_av2_operating_point(mut self, point: Av2OperatingPoint) -> Self {
        self.av2_operating_point = Some(point);
        self
    }

    pub fn av2_operating_point(self) -> Option<Av2OperatingPoint> {
        self.av2_operating_point
    }

    /// Parse three decimal identifiers. X=31 selects the global OPS namespace.
    pub fn parse_av2_operating_point(text: &str) -> AnalyzerResult<Av2OperatingPoint> {
        let invalid = || {
            crate::AnalyzerError::InvalidRange(
                "expected AV2 X:OPS:INDEX with X in 0..=31 (31 for global), OPS in 0..=15 and INDEX in 0..=6"
                    .into(),
            )
        };
        let mut ids = text.split(':');
        let mut number = || {
            ids.next()
                .filter(|v| v.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|v| v.parse::<u8>().ok())
                .ok_or_else(invalid)
        };
        let (x, set, index) = (number()?, number()?, number()?);
        if ids.next().is_some() {
            return Err(invalid());
        }
        Av2OperatingPoint::try_new(x, set, index).map_err(|_| invalid())
    }

    pub(crate) fn av2_end(self) -> ingest::elementary::Av2End {
        if self.av2_complete_stream {
            ingest::elementary::Av2End::Bitstream
        } else {
            ingest::elementary::Av2End::Recording
        }
    }

    /// Declare that all OBUs of an AV2 bitstream are present (AV2 §7.1).
    /// Applies to Annex B AV2, AV02 IVF, or all AV2 tracks in one local
    /// MP4 file with its own initialization and complete media data.
    /// Opening a recording without it leaves unreleased outputs pending.
    pub fn with_av2_complete_stream(mut self) -> Self {
        self.av2_complete_stream = true;
        self
    }

    pub fn av2_complete_stream(self) -> bool {
        self.av2_complete_stream
    }

    pub fn with_vvc_operating_point(mut self, point: VvcOperatingPoint) -> Self {
        self.vvc_operating_point = Some(point);
        self
    }

    pub fn vvc_operating_point(self) -> Option<VvcOperatingPoint> {
        self.vvc_operating_point
    }

    /// Command-line form shared by all frontends. The referenced VPS and
    /// the actual layer census are checked when the recording is opened.
    pub fn parse_vvc_operating_point(text: &str) -> AnalyzerResult<VvcOperatingPoint> {
        let invalid = || {
            crate::AnalyzerError::InvalidRange(
                "expected VVC OLS:HTID with OLS in 0..=256 and HTID in 0..=6".into(),
            )
        };
        let (ols, htid) = text.split_once(':').ok_or_else(invalid)?;
        if !ols.bytes().chain(htid.bytes()).all(|c| c.is_ascii_digit()) {
            return Err(invalid());
        }
        VvcOperatingPoint::try_new(
            ols.parse().map_err(|_| invalid())?,
            htid.parse().map_err(|_| invalid())?,
        )
        .map_err(|_| invalid())
    }

    pub fn open_file(self, path: impl AsRef<Path>) -> AnalyzerResult<AnalysisSession> {
        self.open_observed(path.as_ref(), &mut ())
    }

    pub fn open_source(
        self,
        source: ByteSource,
        format: InputFormat,
    ) -> AnalyzerResult<AnalysisSession> {
        self.open_source_observed(source, format, &mut ())
    }
}

/// Static composition of the built-in recording readers.
#[derive(Debug, Default, Clone, Copy)]
pub struct Inputs;

impl Inputs {
    /// Open and index a media recording or capture from disk via `memmap2`.
    pub fn open_file(path: impl AsRef<Path>) -> AnalyzerResult<AnalysisSession> {
        InputOptions::default().open_file(path)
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
        InputOptions::default().open_source(source, format)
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
    use codec_aac::raw_data_block::{LcConfig, LcConfigError};
    LcConfig::try_from(asc).err().map(|error| match error {
        LcConfigError::Profile => crate::codecs::aac_profile(),
        LcConfigError::Channels(channels) => crate::codecs::aac_channels(channels),
        LcConfigError::SampleRate => crate::codecs::aac_sample_rate(),
        LcConfigError::CoreCoder => crate::codecs::aac_core_coder(),
    })
}
