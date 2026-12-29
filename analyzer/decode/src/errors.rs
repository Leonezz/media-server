use std::fmt;

use analyzer_core::{
    AnalyzerError, CodecKind, FrameId, InspectMessage, MediaFrame, ReferenceError,
};
use thiserror::Error;
use yams_diagnostics::{
    ContextError, Diagnostic, Reason, find_source, frame, reason, with_context,
};

pub use analyzer_playback::errors::*;
#[with_context]
#[derive(Debug, Error)]
pub(crate) enum VideoIssue {
    #[error("{source}")]
    InRecord {
        id: FrameId,
        #[source]
        source: Box<Self>,
    },
    #[error("{0}")]
    Invalid(&'static str),
    #[error("Video seek cancelled")]
    Cancelled,
    #[error("Corrupted frame decoded best-effort")]
    Corrupted,
    #[error("Error propagated from a damaged reference in GOP #{0}")]
    Propagated(u32),
    #[error("Preview requires a separate alpha bitstream. Bitstream inspection is available.")]
    SeparateAlpha,
    #[error("No picture decoder for {codec} {kind}. Bitstream inspection is available.")]
    Unsupported { codec: String, kind: &'static str },
    #[context(from = analyzer_playback::PlaneError, diagnostic)]
    #[error("Could not copy visible video samples")]
    Planes,
    #[context(from = AnalyzerError, diagnostic)]
    #[error("Video sample data unavailable")]
    Data,
    #[context(from = ReferenceError, diagnostic)]
    #[error("Video reference index unavailable")]
    Index,
    #[context(from = codec_h264::decode::DecodeError)]
    #[error("{}", avc_failure(.0).1)]
    Avc,
    #[context(from = analyzer_core::presentation::MissingDependency)]
    #[error("Missing picture dependency")]
    Missing,
    #[context(from = codec_vp8::errors::Vp8CodecError)]
    #[error("Invalid VP codec configuration")]
    VpConfig,
    #[context(from = codec_av1::decode::DecodeError)]
    #[error("{}", av1_failure(.0).1)]
    Av1,
    #[context(from = codec_vp9::decode::DecodeError)]
    #[error("{}", vp9_failure(.0).1)]
    Vp9,
    #[context(from = codec_vp8::decode::DecodeError)]
    #[error("{}", vp8_failure(.0).1)]
    Vp8,
    #[context(from = wire_codec::GraftError, diagnostic)]
    #[error("Could not attach video partition syntax")]
    Partition,
    #[context(from = codec_prores::ProResError, diagnostic)]
    #[error("Could not reconstruct ProRes frame")]
    ProRes,
    #[context]
    #[error("HEVC suffix scan incomplete")]
    HevcSuffix,
    #[context]
    #[error("Invalid HEVC picture hash declaration")]
    HevcHash,
    #[context]
    #[error("HEVC suffix exceeds the scan budget")]
    HevcSuffixLimit,
    #[context(from = codec_hevc::decode::DecodeError, diagnostic)]
    #[error("{}", hevc_failure(.0))]
    Hevc,
}

impl VideoIssue {
    pub(crate) fn in_record(self, id: FrameId) -> Self {
        Self::InRecord {
            id,
            source: Box::new(self),
        }
    }

    fn detail(&self) -> &dyn fmt::Display {
        // Only the local, reviewed projection is suitable for the UI.
        match self {
            VideoIssue::Missing(source) => {
                match find_source::<analyzer_core::presentation::MissingDependency>(source) {
                    Some(error) => error,
                    None => &"Missing picture dependency",
                }
            }
            VideoIssue::Vp8(source) => {
                match find_source::<codec_vp8::decode::DecodeError>(source) {
                    Some(error @ codec_vp8::decode::DecodeError::MotionVector { .. }) => error,
                    _ => self,
                }
            }
            VideoIssue::Index(source) => match find_source::<ReferenceError>(source) {
                Some(error) => error,
                None => &"Video reference index unavailable",
            },
            VideoIssue::Hevc(source) => {
                match find_source::<codec_hevc::decode::DecodeError>(source) {
                    Some(error @ codec_hevc::decode::DecodeError::MissingCtu(_)) => error,
                    _ => self,
                }
            }
            issue => issue,
        }
    }

    #[track_caller]
    pub(crate) fn damaged(frame: &MediaFrame) -> FrameError {
        if frame.is_corrupted {
            VideoIssue::Corrupted.at(frame.id, "preview")
        } else {
            VideoIssue::Propagated(frame.gop_index).at(frame.id, "preview")
        }
    }

    pub(crate) fn unsupported(frame: &MediaFrame) -> Self {
        let codec = match &frame.codec {
            CodecKind::Unknown(_) => "unknown codec",
            known => known.short_name(),
        };
        Self::Unsupported {
            codec: codec.to_owned(),
            kind: frame.kind.short_badge(),
        }
    }

    #[track_caller]
    pub(crate) fn at(self, frame: FrameId, stage: &'static str) -> FrameError {
        if let Self::InRecord { id, source } = self {
            return source.at(id, stage);
        }
        let context =
            frame!("decode.video", frame_id = frame.0, stage).with_reason(self.diagnostic());
        FrameError::new(
            frame,
            stage,
            self.detail().to_string(),
            ContextError::with_frame(self, context),
        )
    }
}

impl From<&'static str> for VideoIssue {
    fn from(summary: &'static str) -> Self {
        Self::Invalid(summary)
    }
}

impl Diagnostic for VideoIssue {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::InRecord { source, .. } => return source.diagnostic(),
            Self::Invalid(_) => reason!("video.invalid"),
            Self::Cancelled => reason!("video.cancelled"),
            Self::Corrupted => reason!("video.corrupted"),
            Self::Propagated(gop) => reason!("video.propagated", gop = *gop),
            Self::Unsupported { .. } => reason!("video.unsupported"),
            Self::SeparateAlpha => reason!("video.separate_alpha"),
            Self::Planes(source) => source.diagnostic_or("video.planes"),
            Self::Data(source) => source.diagnostic_or("video.data"),
            Self::Index(source) => source.diagnostic_or("video.index"),
            Self::Avc(source) => {
                use codec_h264::decode::DecodeError;
                let reason = reason!(avc_failure(source).0);
                match find_source::<DecodeError>(source) {
                    Some(DecodeError::Macroblock { slice, address, .. }) => {
                        reason.field("slice", *slice).field("address", *address)
                    }
                    Some(DecodeError::ComplementaryField { slice, .. }) => {
                        reason.field("slice", *slice)
                    }
                    _ => reason,
                }
            }
            Self::Missing(_) => reason!("video.missing_dependency"),
            Self::VpConfig(_) => reason!("vp.config"),
            Self::Av1(source) => reason!(av1_failure(source).0),
            Self::Vp9(source) => reason!(vp9_failure(source).0),
            Self::Vp8(source) => reason!(vp8_failure(source).0),
            Self::HevcSuffix(source) => source.diagnostic_or("hevc.suffix"),
            Self::HevcHash(source) => source.diagnostic_or("hevc.hash_invalid"),
            Self::HevcSuffixLimit(source) => source.diagnostic_or("hevc.suffix_limit"),
            Self::Hevc(source) => source.diagnostic_or("hevc.decoder"),
            Self::Partition(source) => source.diagnostic_or("video.partition"),
            Self::ProRes(source) => source.diagnostic_or("prores.decoder"),
        })
    }
}

/// Keep the reviewed UI summary, never the backend's private tool name.
/// A segment or macroblock can wrap the actual unsupported coding mode.
pub(crate) fn video_inspection_error(error: FrameError) -> InspectMessage {
    use yams_diagnostics::typed_causes;
    let unsupported = typed_causes::<codec_h264::decode::DecodeError>(&error)
        .any(|e| matches!(e, codec_h264::decode::DecodeError::Unsupported(_)))
        || typed_causes::<codec_hevc::decode::DecodeError>(&error)
            .any(|e| matches!(e, codec_hevc::decode::DecodeError::Unsupported(_)))
        || matches!(
            find_source::<codec_av1::decode::DecodeError>(&error),
            Some(codec_av1::decode::DecodeError::Unsupported)
        )
        || typed_causes::<codec_vp8::decode::DecodeError>(&error).any(vp8_reserved)
        || typed_causes::<codec_vp9::decode::DecodeError>(&error).any(vp9_reserved)
        || typed_causes::<codec_prores::ProResError>(&error)
            .any(|e| matches!(e, codec_prores::ProResError::Version(_)))
        || typed_causes::<VideoIssue>(&error).any(|e| {
            matches!(
                e,
                VideoIssue::Unsupported { .. } | VideoIssue::SeparateAlpha
            )
        });
    let summary = error.summary().to_owned();
    if unsupported {
        InspectMessage::Unsupported {
            summary,
            cause: error.diagnostic_or("video.unsupported"),
        }
    } else {
        InspectMessage::Invalid(summary)
    }
}

fn avc_failure(source: &ContextError) -> (&'static str, &'static str) {
    use codec_h264::{decode::DecodeError, errors::H264CodecError};
    let Some(mut cause) = find_source::<DecodeError>(source) else {
        return ("avc.decode", "AVC picture decoding failed");
    };
    while let DecodeError::Macroblock { source, .. }
    | DecodeError::ComplementaryField { source, .. } = cause
    {
        cause = source;
    }
    match cause {
        DecodeError::Header(
            H264CodecError::MissingSps { .. } | H264CodecError::MissingPps { .. },
        ) => ("avc.missing_configuration", "Missing AVC SPS or PPS"),
        DecodeError::Header(_) => ("avc.header", "Invalid AVC slice header"),
        DecodeError::MultiplePictures => (
            "avc.multiple_pictures",
            "Frame contains multiple AVC pictures",
        ),
        DecodeError::Cancelled => ("video.cancelled", "AVC picture decode cancelled"),
        DecodeError::Limit(_) => ("avc.limit", "AVC decoding limit exceeded"),
        DecodeError::MissingReference { .. } => ("avc.reference", "Missing AVC reference picture"),
        DecodeError::Unsupported(_) => (
            "avc.unsupported",
            "Unsupported AVC coding mode. Bitstream inspection is available.",
        ),
        _ => ("avc.syntax", "Invalid or truncated AVC slice data"),
    }
}

fn av1_failure(source: &ContextError) -> (&'static str, &'static str) {
    use codec_av1::{
        decode::{DecodeError, tiles::TileError},
        errors::Av1CodecError,
    };
    use wire_codec::WireCodecError;
    match find_source::<DecodeError>(source) {
        Some(
            DecodeError::Tile(TileError::Truncated { .. })
            | DecodeError::Header(Av1CodecError::TruncatedObu { .. })
            | DecodeError::Header(Av1CodecError::Wire(WireCodecError::UnexpectedEof { .. }))
            | DecodeError::Wire(WireCodecError::UnexpectedEof { .. }),
        ) => ("av1.truncated", "Truncated AV1 frame or tile group"),
        Some(DecodeError::Header(Av1CodecError::MissingReference { .. })) => {
            ("av1.keyframe", "Missing AV1 reference picture")
        }
        Some(DecodeError::Unsupported) => (
            "av1.unsupported",
            "Unsupported AV1 profile, bit depth or color configuration",
        ),
        Some(DecodeError::Tile(TileError::Limit)) => {
            ("av1.size", "AV1 picture exceeds the decode limit")
        }
        Some(DecodeError::Tile(TileError::Cancelled)) => {
            ("video.cancelled", "Video seek cancelled")
        }
        _ => ("av1.decoder", "Invalid AV1 picture data"),
    }
}

// Reserved extensions can require a newer decoder. A prohibited combination
// of known fields (for example VP9 profile 1 with 4:2:0) is still malformed.
fn vp9_reserved(error: &codec_vp9::decode::DecodeError) -> bool {
    use codec_vp9::{decode::DecodeError, errors::Vp9CodecError, header::Vp9ColorSpace};
    matches!(error, DecodeError::Header(Vp9CodecError::InvalidColorSpace(space))
        if *space == Vp9ColorSpace::Reserved.as_u8())
}

fn vp8_reserved(error: &codec_vp8::decode::DecodeError) -> bool {
    use codec_vp8::{decode::DecodeError, errors::Vp8CodecError};
    matches!(
        error,
        DecodeError::ColorSpace | DecodeError::Header(Vp8CodecError::InvalidVersion(_))
    )
}

fn vp9_failure(source: &ContextError) -> (&'static str, &'static str) {
    use codec_vp9::{decode::DecodeError, errors::Vp9CodecError};
    use wire_codec::WireCodecError::UnexpectedEof;
    match find_source::<DecodeError>(source) {
        Some(DecodeError::MissingReference(_)) => ("vp9.keyframe", "Missing VP9 reference picture"),
        Some(DecodeError::Header(Vp9CodecError::MissingContext(_))) => {
            ("vp9.context", "Uninitialized VP9 probability context")
        }
        Some(
            DecodeError::Truncated
            | DecodeError::Wire(UnexpectedEof { .. })
            | DecodeError::Header(
                Vp9CodecError::EmptyFrame | Vp9CodecError::Wire(UnexpectedEof { .. }),
            ),
        ) => ("vp9.truncated", "Truncated VP9 frame"),
        Some(error) if vp9_reserved(error) => ("vp9.unsupported", "Reserved VP9 color space"),
        Some(DecodeError::Header(
            Vp9CodecError::InvalidProfile(_)
            | Vp9CodecError::InvalidSrgbProfile(_)
            | Vp9CodecError::InvalidColorSpace(_)
            | Vp9CodecError::InvalidDepth { .. }
            | Vp9CodecError::InvalidSampling { .. }
            | Vp9CodecError::InvalidSrgbFormat,
        )) => (
            "vp9.invalid_configuration",
            "Invalid VP9 profile or color configuration",
        ),
        Some(DecodeError::Dimensions { .. }) => {
            ("vp9.size", "VP9 dimensions exceed the decode limit")
        }
        Some(DecodeError::Scale | DecodeError::ReferenceFormat) => {
            ("vp9.reference", "Incompatible VP9 reference picture")
        }
        Some(DecodeError::Cancelled) => ("video.cancelled", "Video seek cancelled"),
        _ => ("vp9.decoder", "Invalid VP9 picture data"),
    }
}

fn vp8_failure(source: &ContextError) -> (&'static str, &'static str) {
    use codec_vp8::decode::DecodeError;
    match find_source::<DecodeError>(source) {
        Some(DecodeError::NeedKeyframe) => ("vp8.keyframe", "Missing VP8 reference picture"),
        Some(DecodeError::Cancelled) => ("video.cancelled", "Video seek cancelled"),
        Some(
            DecodeError::Truncated
            | DecodeError::Wire(wire_codec::WireCodecError::UnexpectedEof { .. })
            | DecodeError::Header(
                codec_vp8::errors::Vp8CodecError::EmptyFrame
                | codec_vp8::errors::Vp8CodecError::Wire(wire_codec::WireCodecError::UnexpectedEof {
                    ..
                }),
            ),
        ) => ("vp8.truncated", "Truncated VP8 partition"),
        Some(DecodeError::Dimensions { .. }) => (
            "vp8.dimensions",
            "VP8 picture exceeds the padded allocation limit. Bitstream inspection is available.",
        ),
        Some(DecodeError::MotionVector { .. }) => ("vp8.motion", "VP8 motion vector out of range"),
        Some(error) if vp8_reserved(error) => {
            ("vp8.unsupported", "Unsupported VP8 version or color space")
        }
        _ => ("vp8.decoder", "Invalid VP8 picture data"),
    }
}

fn hevc_failure(source: &ContextError) -> &'static str {
    use codec_hevc::decode::DecodeError;
    let mut failure = find_source::<DecodeError>(source);
    while let Some(DecodeError::Segment { source, .. }) = failure {
        failure = Some(source);
    }
    match failure {
        Some(DecodeError::Unsupported(_)) => "Unsupported HEVC feature",
        Some(DecodeError::MissingReference { .. }) => "Missing HEVC reference",
        Some(DecodeError::MissingCtu(_)) => "Incomplete HEVC picture",
        Some(DecodeError::Limit(_)) => "HEVC picture exceeds decoder limits",
        Some(DecodeError::Cancelled) => "Video seek cancelled",
        Some(DecodeError::Data(wire_codec::WireCodecError::UnexpectedEof { .. })) => {
            "Truncated HEVC slice"
        }
        _ => "Invalid HEVC picture data",
    }
}

#[with_context]
#[derive(Debug, Error)]
pub(crate) enum AudioIssue {
    /// A prerequisite has already been attributed to its physical packet.
    /// Decoding and syntax inspection share the same warm-up routines.
    #[error("{0}")]
    Preroll(#[source] DecodeError),
    #[error("Audio analysis cancelled")]
    Cancelled,
    #[error("Invalid indexed audio access unit")]
    InvalidUnit,
    #[error("The audio frame disagrees with its decoder configuration")]
    Configuration,
    #[error("Missing continuous audio history before frame #{0}")]
    History(u32),
    #[context(from = codec_mp3::Mp3Error, diagnostic)]
    #[error("Invalid MPEG Layer III frame")]
    Mp3,
    #[context(from = codec_mp3::decode::DecodeError, diagnostic)]
    #[error("{}", layer3_failure(.0))]
    Layer3,
    #[context(from = codec_ac3::Ac3Error, diagnostic)]
    #[error("{}", ac3_failure(.0))]
    Ac3,
    #[context(from = codec_flac::FlacError, diagnostic)]
    #[error("Invalid FLAC frame")]
    Flac,
    #[context(from = codec_alac::AlacError, diagnostic)]
    #[error("{}", alac_failure(.0))]
    Alac,
    #[context(from = analyzer_inputs::ingest::mp4::AlacSampleError, diagnostic)]
    #[error("Cannot decode Apple Lossless sample")]
    AlacSample,
    #[context(from = analyzer_playback::IntegerPcmError)]
    #[error("Invalid integer PCM output")]
    IntegerPcm,
    #[context(from = analyzer_playback::AudioSampleCodeError)]
    #[error("Invalid coded sample evidence")]
    SampleCode,
    #[error("{0}")]
    Unsupported(&'static str),
    #[error("Damaged or empty audio packet")]
    Damaged,
    #[error("Missing audio sequence header")]
    MissingHeader,
    #[error("Invalid audio sequence header (frame #{0})")]
    InvalidHeader(u32),
    #[error("ADTS payload does not match its header")]
    AdtsRange,
    #[context(from = AnalyzerError, diagnostic)]
    #[error("Audio sample data unavailable")]
    Data,
    #[context]
    #[error("Invalid ADTS frame")]
    Adts,
    #[context]
    #[error("Invalid AAC sequence header")]
    AacHeader,
    #[context(from = wire_codec::GraftError, diagnostic)]
    #[error("Cannot expand the selected audio syntax")]
    AudioSyntax,
    #[context]
    #[error("Unsupported AAC object type")]
    ObjectType,
    #[context(from = codec_opus::errors::OpusCodecError, diagnostic)]
    #[error("Invalid Opus packet")]
    OpusPacket,
    #[context]
    #[error("Invalid Opus sequence header")]
    OpusHeader,
    #[context(from = codec_aac::raw_data_block::AacCoreConfigError, diagnostic)]
    #[error("Unsupported AAC decoder configuration")]
    AacInit,
    #[context(from = codec_aac::decode::DecodeError, diagnostic)]
    #[error("{}", aac_failure(.0))]
    AacBackend,
    #[context(from = codec_aac::errors::AACCodecError, diagnostic)]
    #[error("Invalid USAC access unit")]
    UsacSyntax,
    #[context(from = codec_aac::decode::usac::DecodeError, diagnostic)]
    #[error("{}", usac_failure(.0))]
    Usac,
    #[context]
    #[error("Opus decoder failed")]
    OpusBackend,
}

fn layer3_failure(source: &ContextError) -> &'static str {
    match find_source::<codec_mp3::decode::DecodeError>(source) {
        Some(codec_mp3::decode::DecodeError::MissingReservoir { .. }) => {
            "Missing previous Layer III main data"
        }
        _ => "Invalid Layer III main data",
    }
}

fn alac_unsupported(source: &ContextError) -> bool {
    find_source::<codec_alac::AlacError>(source).is_some_and(codec_alac::AlacError::is_unsupported)
}

fn alac_failure(source: &ContextError) -> &'static str {
    if alac_unsupported(source) {
        "Unsupported Apple Lossless feature"
    } else {
        "Invalid Apple Lossless data"
    }
}

fn ac3_failure(source: &ContextError) -> &'static str {
    use codec_ac3::{Ac3Error, Eac3Feature::*};
    match find_source::<Ac3Error>(source) {
        Some(Ac3Error::UnsupportedEac3(feature)) => match feature {
            DependentSubstream => "An E-AC-3 dependent frame requires its parent programme",
            AdditionalService => "A non-primary E-AC-3 frame requires a programme selection",
            TransientLookbehind => "E-AC-3 transient requires PCM before its announcing frame",
            OverlappingTransients => "Overlapping E-AC-3 transient corrections on one channel",
        },
        Some(Ac3Error::MissingProgram { .. }) => "Selected E-AC-3 programme is absent",
        Some(Ac3Error::ProgramChannels { .. }) => {
            "Selected E-AC-3 programme exceeds the output channel limit"
        }
        Some(Ac3Error::ConflictingChannel { .. }) => {
            "E-AC-3 dependent substreams supply the same speaker"
        }
        Some(Ac3Error::ProgramId { .. }) => "E-AC-3 programme ID must be in 0..=7",
        _ => "Invalid AC-3 or E-AC-3 sync frame or audio block",
    }
}

impl AudioIssue {
    pub(crate) fn unsupported_configuration(&self) -> bool {
        use codec_aac::decode::DecodeError as Aac;
        use codec_ac3::Ac3Error;
        match self {
            Self::Alac(source) => alac_unsupported(source),
            Self::AlacSample(source) => {
                find_source::<analyzer_inputs::ingest::mp4::AlacSampleError>(source)
                    .is_some_and(analyzer_inputs::ingest::mp4::AlacSampleError::is_unsupported)
            }
            Self::Ac3(source) => matches!(
                find_source::<Ac3Error>(source),
                Some(
                    Ac3Error::UnsupportedEac3(_)
                        | Ac3Error::ProgramId { .. }
                        | Ac3Error::MissingProgram { .. }
                        | Ac3Error::ProgramChannels { .. }
                )
            ),
            Self::Usac(source) => {
                find_source::<codec_aac::usac_frame::SynthesisLimit>(source).is_some()
            }
            Self::AacBackend(source) => matches!(
                find_source::<Aac>(source),
                Some(
                    Aac::Unsupported { .. }
                        | Aac::Config(_)
                        | Aac::Spatial(codec_aac::decode::SpatialError::UnsupportedPayload { .. })
                )
            ),
            Self::Unsupported(_) | Self::ObjectType(_) | Self::AacInit(_) => true,
            _ => false,
        }
    }

    pub(crate) fn inspection_message(self) -> InspectMessage {
        let summary = self.to_string();
        if !self.unsupported_configuration() {
            return InspectMessage::Invalid(summary);
        }
        let cause = self.diagnostic_or("audio.unsupported");
        InspectMessage::Unsupported { summary, cause }
    }

    #[track_caller]
    pub(crate) fn preroll(self, frame: &MediaFrame, stage: &'static str) -> Self {
        Self::Preroll(self.at(frame, stage))
    }

    #[track_caller]
    pub(crate) fn inspection(self, id: FrameId) -> FrameError {
        if let Self::Preroll(
            DecodeError::DecoderFailed(error) | DecodeError::UnsupportedTrack(error),
        ) = self
        {
            return error;
        }
        let context = frame!("audio.inspect", frame_id = id.0).with_reason(self.diagnostic());
        FrameError::new(
            id,
            "audio.inspect",
            self.to_string(),
            ContextError::with_frame(self, context),
        )
    }

    #[track_caller]
    pub(crate) fn at(self, frame: &MediaFrame, stage: &'static str) -> DecodeError {
        if let Self::Preroll(error) = self {
            return error;
        }
        if matches!(self, Self::Cancelled) {
            return DecodeError::Cancelled;
        }
        let context = frame!(
            "decode.audio",
            frame_id = frame.id.0,
            track_id = frame.track_id.0,
            stage,
            pts_ms = frame.pts_ms,
            offset = frame.payload_range.start,
            bytes = frame.payload_range.len()
        )
        .with_reason(self.diagnostic());
        let wrap = if self.unsupported_configuration() {
            DecodeError::UnsupportedTrack
        } else {
            DecodeError::DecoderFailed
        };
        wrap(FrameError::new(
            frame.id,
            stage,
            self.to_string(),
            ContextError::with_frame(self, context),
        ))
    }
}

impl Diagnostic for AudioIssue {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Preroll(source) => return source.diagnostic(),
            Self::Cancelled => reason!("audio.cancelled"),
            Self::InvalidUnit => reason!("audio.invalid_unit"),
            Self::Configuration => reason!("audio.config_mismatch"),
            Self::History(id) => reason!("audio.missing_history", frame_id = *id),
            Self::Mp3(source) => source.diagnostic_or("mp3.frame"),
            Self::Layer3(source) => source.diagnostic_or("mp3.main_data"),
            Self::Ac3(source) => source.diagnostic_or("ac3.frame"),
            Self::Flac(source) => source.diagnostic_or("flac.frame"),
            Self::Alac(source) => source.diagnostic_or("alac.packet"),
            Self::AlacSample(source) => source.diagnostic_or("mp4.alac_sample"),
            Self::IntegerPcm(_) => reason!("audio.integer_pcm"),
            Self::SampleCode(_) => reason!("audio.sample_code"),
            Self::Unsupported(_) => reason!("audio.unsupported"),
            Self::Damaged => reason!("audio.damaged"),
            Self::MissingHeader => reason!("audio.missing_header"),
            Self::InvalidHeader(id) => reason!("audio.invalid_header", header_id = *id),
            Self::AdtsRange => reason!("aac.adts_range"),
            Self::Data(source) => source.diagnostic_or("audio.data"),
            Self::Adts(source) => source.diagnostic_or("aac.adts"),
            Self::AacHeader(source) => source.diagnostic_or("aac.header"),
            Self::AudioSyntax(source) => source.diagnostic_or("audio.syntax"),
            Self::ObjectType(source) => source.diagnostic_or("aac.object_type"),
            Self::OpusPacket(source) => source.diagnostic_or("opus.packet"),
            Self::OpusHeader(source) => source.diagnostic_or("opus.header"),
            Self::AacInit(source) | Self::AacBackend(source) => source.diagnostic_or("aac.decoder"),
            Self::UsacSyntax(source) => source.diagnostic_or("aac.usac.syntax"),
            Self::Usac(source) => source.diagnostic_or("aac.usac.decoder"),
            Self::OpusBackend(source) => source.diagnostic_or("opus.decoder"),
        })
    }
}

fn usac_failure(source: &ContextError) -> String {
    use codec_aac::decode::usac::DecodeError;
    match find_source::<DecodeError>(source) {
        Some(DecodeError::Syntax(_)) => "Invalid USAC access unit".into(),
        Some(e) => e.to_string(),
        None => "USAC decoder failed".into(),
    }
}

fn aac_failure(source: &ContextError) -> &'static str {
    use codec_aac::decode::{DecodeError, SpatialError};
    match find_source::<DecodeError>(source) {
        Some(DecodeError::Spatial(error)) => match error {
            SpatialError::MissingFrame => "Missing AAC LD-MPS frame",
            SpatialError::MultipleFrames { .. } => "Multiple AAC LD-MPS frames in one block",
            SpatialError::UnsupportedPayload { .. } => {
                "Unsupported AAC LD-MPS fragment or configuration change"
            }
            SpatialError::MissingReference { .. } => "Missing previous AAC LD-MPS parameters",
            SpatialError::IncompleteSmoothing { .. } => "Incomplete AAC LD-MPS smoothing data",
            SpatialError::Downmix => "AAC downmix does not match the LD-MPS configuration",
        },
        Some(DecodeError::MissingPrediction { .. }) => "Missing previous AAC Main predictor state",
        Some(DecodeError::MissingLtp { .. }) => "Missing earlier AAC LTP samples",
        Some(DecodeError::MissingOverlap) => "Missing previous AAC overlap",
        Some(DecodeError::MissingHeader { .. }) => {
            "Missing previous AAC extension header or envelope"
        }
        Some(DecodeError::Unsupported { .. }) => "Unsupported AAC coding tool",
        Some(DecodeError::Config(_)) => "Unsupported AAC decoder configuration",
        Some(DecodeError::FrameSize { .. }) => "AAC raw data block exceeds its channel budget",
        Some(DecodeError::Layout { .. }) => "AAC channel elements disagree with configuration",
        Some(DecodeError::Wire(wire_codec::WireCodecError::UnexpectedEof { .. })) => {
            "Truncated AAC data"
        }
        _ => "Invalid AAC data",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yams_diagnostics::DiagnosticReport;

    #[test]
    fn vp8_replay_preserves_partition_errors_and_frame_identity() {
        use codec_vp8::decode::{CaptureMode, Decoded, Decoder, FrameRequest};
        use wire_codec::{WireCodecError, WireDecodeWith};
        // An interframe declares five control bytes. Only two follow.
        let bytes = &[0xb1, 0, 0, 0x55, 0x66][..];
        let mut decoder = Decoder::new();
        let Err(cause) = Decoded::decode_with_exact(
            bytes,
            FrameRequest {
                decoder: &mut decoder,
                origin: (),
                capture: CaptureMode::None,
                cancelled: &mut || false,
            },
        ) else {
            panic!("accepted a short control partition")
        };
        let error = VideoIssue::from(cause).at(FrameId(7), "picture.replay");
        assert_eq!(error.frame_id(), FrameId(7));
        assert_eq!(error.stage(), "picture.replay");
        assert!(matches!(
            find_source::<WireCodecError>(&error),
            Some(WireCodecError::UnexpectedEof { .. })
        ));
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "vp8.truncated");
        assert!(error.to_string().contains("Truncated VP8 partition"));
    }

    #[test]
    fn vp9_replay_preserves_a_short_compressed_header_and_frame_identity() {
        use codec_vp9::decode::{Capture, Decoded, Decoder, FrameRequest};
        use wire_codec::{WireCodecError, WireDecodeWith};

        // First IVF picture, cut one byte into the compressed header.
        let bytes = &include_bytes!("../tests/vp9.ivf")[44..44 + 19];
        let Err(cause) = Decoded::decode_with_exact(
            bytes,
            FrameRequest {
                decoder: &mut Decoder::new(),
                origin: (),
                capture: Capture::Off,
                cancelled: &mut || false,
            },
        ) else {
            panic!("accepted an incomplete VP9 picture")
        };
        let error = VideoIssue::from(cause).at(FrameId(3), "picture.decode");
        assert_eq!(error.frame_id(), FrameId(3));
        assert_eq!(error.stage(), "picture.decode");
        assert!(matches!(
            find_source::<WireCodecError>(&error),
            Some(WireCodecError::UnexpectedEof { .. })
        ));
        assert_eq!(DiagnosticReport::capture(&error).code(), "vp9.truncated");
    }

    #[test]
    fn av1_replay_distinguishes_short_obus_from_empty_reference_slots() {
        use codec_av1::{
            decode::{ParsedObu, SyntaxReader, SyntaxRequest},
            errors::Av1CodecError,
            seq::Av1SequenceHeader,
        };
        use wire_codec::{WireCodecError, WireDecodeWith};

        let ivf = include_bytes!("../tests/av1-tiles.ivf");
        let seq = Av1SequenceHeader::parse_payload(&ivf[48..58]).unwrap();
        let mut reader = SyntaxReader::new(seq);
        let mut fail = |bytes: &[u8]| {
            let Err(cause) = ParsedObu::decode_with_exact(
                bytes,
                SyntaxRequest {
                    reader: &mut reader,
                    cancelled: &mut || false,
                },
            ) else {
                panic!("accepted an incomplete AV1 instruction")
            };
            VideoIssue::from(cause).at(FrameId(3), "picture.inspect")
        };
        let truncated = fail(&ivf[58..71]);
        assert_eq!(truncated.frame_id(), FrameId(3));
        assert_eq!(truncated.stage(), "picture.inspect");
        assert!(matches!(
            find_source::<Av1CodecError>(&truncated),
            Some(Av1CodecError::TruncatedObu {
                declared_len: 12,
                remaining: 11,
                ..
            })
        ));
        assert!(matches!(
            find_source::<WireCodecError>(&truncated),
            Some(WireCodecError::UnexpectedEof { .. })
        ));
        assert_eq!(
            DiagnosticReport::capture(&truncated).code(),
            "av1.truncated"
        );

        let empty = fail(&[0x1a, 1, 0xc8]);
        assert!(matches!(
            find_source::<Av1CodecError>(&empty),
            Some(Av1CodecError::MissingReference { slot: 4 })
        ));
        assert_eq!(DiagnosticReport::capture(&empty).code(), "av1.keyframe");
        assert_eq!(empty.summary(), "Missing AV1 reference picture");
    }

    #[test]
    fn unit_pages_preserve_unsupported_tools_without_exposing_private_details() {
        use codec_h264::decode::DecodeError as Avc;
        use codec_hevc::decode::DecodeError as Hevc;
        let nested = Avc::ComplementaryField {
            slice: 2,
            source: Box::new(Avc::Macroblock {
                slice: 2,
                address: 7,
                source: Box::new(Avc::Unsupported("private-feature")),
            }),
        };
        let segment = Hevc::Segment {
            segment: 2,
            ctu: 7,
            position: wire_codec::BitPos::from_byte(4),
            source: Box::new(Hevc::Unsupported("private-feature")),
        };
        for (error, code) in [
            (VideoIssue::from(nested), "avc.unsupported"),
            (VideoIssue::from(segment), "hevc.unsupported"),
            (
                VideoIssue::from(codec_vp8::decode::DecodeError::ColorSpace),
                "vp8.unsupported",
            ),
            (
                VideoIssue::from(codec_vp8::decode::DecodeError::Header(
                    codec_vp8::errors::Vp8CodecError::InvalidVersion(6),
                )),
                "vp8.unsupported",
            ),
            (
                VideoIssue::from(codec_vp9::decode::DecodeError::Header(
                    codec_vp9::errors::Vp9CodecError::InvalidColorSpace(
                        codec_vp9::header::Vp9ColorSpace::Reserved.as_u8(),
                    ),
                )),
                "vp9.unsupported",
            ),
            (
                VideoIssue::from(codec_prores::ProResError::Version(3)),
                "prores.version",
            ),
            (VideoIssue::SeparateAlpha, "video.separate_alpha"),
            (
                VideoIssue::Unsupported {
                    codec: "test".into(),
                    kind: "picture",
                },
                "video.unsupported",
            ),
            (
                VideoIssue::from(codec_av1::decode::DecodeError::Unsupported),
                "av1.unsupported",
            ),
        ] {
            let failure = error.at(FrameId(4), "picture.inspect");
            let expected = failure.diagnostic().unwrap();
            let message = video_inspection_error(failure);
            assert!(!format!("{message} {message:?}").contains("private-feature"));
            let InspectMessage::Unsupported { cause, .. } = message else {
                panic!("lost the classification of {code}");
            };
            assert_eq!(cause.code(), code);
            assert_eq!(cause, expected);
        }
        let invalid =
            VideoIssue::from(Hevc::Invalid("private-feature")).at(FrameId(7), "hevc.inspect");
        assert!(matches!(
            video_inspection_error(invalid),
            InspectMessage::Invalid(_)
        ));
    }

    #[test]
    fn audio_inspection_uses_reviewed_summaries_and_preserves_categories() {
        use codec_aac::{
            decode::{DecodeError as Aac, Decoder},
            mpeg4_configuration::audio_specific_config::AudioSpecificConfig,
        };
        // AAC-LC, 48 kHz, reserved channelConfiguration 9. Adding support
        // for another valid audio object type must not invalidate this fixture.
        let reserved = AudioSpecificConfig::parse(&[0x11, 0xc8]).unwrap();
        let Err(config_error @ Aac::Config(_)) = Decoder::try_new(&reserved) else {
            panic!("reserved AAC channel configuration accepted");
        };
        use codec_ac3::{Ac3Error, Eac3Feature};
        for (issue, code) in [
            (
                AudioIssue::from(Aac::Unsupported {
                    tool: "private-feature",
                    bit: 27,
                }),
                "aac.unsupported_tool",
            ),
            (AudioIssue::from(config_error), "aac.lc_channels"),
            (
                AudioIssue::from(Ac3Error::UnsupportedEac3(Eac3Feature::DependentSubstream)),
                "eac3.unsupported_tool",
            ),
        ] {
            let direct = issue.diagnostic().unwrap();
            let message = issue.inspection_message();
            assert!(!format!("{message} {message:?}").contains("private-feature"));
            let InspectMessage::Unsupported { cause, .. } = message else {
                panic!("lost the classification of {code}");
            };
            assert_eq!(cause.code(), code);
            assert_eq!(cause, direct);
            if code == "aac.unsupported_tool" {
                assert_eq!(cause, reason!("aac.unsupported_tool", bit = 27usize));
            }
        }
        let crc = AudioIssue::from(Ac3Error::Crc {
            part: 1,
            residue: 7,
        });
        assert!(matches!(
            crc.inspection_message(),
            InspectMessage::Invalid(_)
        ));
    }

    #[test]
    fn aac_tool_names_stay_in_the_typed_source_even_with_nested_diagnostics() {
        use codec_aac::decode::DecodeError as Aac;
        let unsupported = || Aac::Unsupported {
            tool: "private-feature",
            bit: 27,
        };
        let error = unsupported();
        let context = frame!("aac.decode", rate_hz = 48000u32, channels = 2usize)
            .with_reason(error.diagnostic());
        for issue in [
            AudioIssue::from(unsupported()),
            AudioIssue::AacBackend(ContextError::with_frame(error, context)),
        ] {
            let failure = issue.inspection(FrameId(1));
            let report = DiagnosticReport::capture(&failure);
            assert_eq!(
                report.reason(),
                Some(&reason!("aac.unsupported_tool", bit = 27usize))
            );
            assert!(!format!("{report} {report:?}").contains("private-feature"));
            assert!(matches!(
                find_source::<Aac>(&failure),
                Some(Aac::Unsupported {
                    tool: "private-feature",
                    bit: 27
                })
            ));
        }
    }

    #[test]
    fn hevc_replay_keeps_the_backend_cause_and_projects_only_its_category() {
        let error = VideoIssue::from(codec_hevc::decode::DecodeError::Unsupported(
            "private-feature",
        ))
        .at(FrameId(9), "hevc.decode");
        let replay = PredictionError::from(error.clone());
        assert!(matches!(
            find_source::<codec_hevc::decode::DecodeError>(&replay),
            Some(codec_hevc::decode::DecodeError::Unsupported(
                "private-feature"
            ))
        ));
        let report = DiagnosticReport::capture(&replay);
        assert_eq!(report.code(), "hevc.unsupported");
        assert_eq!(report, DiagnosticReport::capture(&error));
        assert!(replay.to_string().contains("Unsupported HEVC feature"));
        assert!(!format!("{replay} {replay:?} {report}").contains("private-feature"));
    }
}
