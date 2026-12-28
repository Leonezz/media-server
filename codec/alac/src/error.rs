use thiserror::Error;

use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum AlacError {
    #[context(from = WireCodecError, diagnostic)]
    #[error("ALAC wire operation failed")]
    Wire,
    #[error("zero ALAC frame length")]
    FrameLength,
    #[error("unsupported ALAC compatible version {0}")]
    Version(u8),
    #[error("ALAC bit depth {0} is outside 1..=32")]
    BitDepth(u8),
    #[error("zero ALAC channel count")]
    ChannelCount,
    #[error("zero ALAC sample rate")]
    SampleRate,
    #[error("expected a 24-byte ALAC channel layout, got {0} bytes")]
    LayoutSize(u32),
    #[error("expected the ALAC channel layout identifier")]
    LayoutId,
    #[error("unsupported ALAC channel layout version or flags {0:#010x}")]
    LayoutVersionFlags(u32),
    #[error("unsupported ALAC channel layout tag {0:#010x}")]
    LayoutTag(u32),
    #[error("nonzero reserved ALAC channel layout field {field}")]
    LayoutReserved { field: u8, value: u32 },
    #[error("ALAC configuration declares {channels} channels but the layout specifies {layout}")]
    LayoutMismatch { channels: u8, layout: u8 },
    #[error("ALAC packet channel count {0} exceeds the supported limit")]
    PacketChannelLimit(u8),
    #[error("ALAC packet exceeds the sample budget ({0} samples per channel)")]
    PacketSampleLimit(u32),
    #[error("too many elements in one ALAC packet")]
    ElementLimit,
    #[error("unsupported ALAC element {0:?}")]
    UnsupportedElement(crate::ElementKind),
    #[error("ALAC packet has {actual} channels, expected {expected}")]
    PacketChannels { expected: u8, actual: u8 },
    #[error("nonzero reserved ALAC audio element header")]
    ReservedHeader,
    #[error("invalid ALAC shifted-byte count {0}")]
    ShiftedBytes(u8),
    #[error("ALAC verbatim element has a separate low-byte plane")]
    EscapeShift,
    #[error("ALAC low plane of {shift} bits leaves no coded high bits at depth {depth}")]
    InvalidLowPlane { depth: u8, shift: u8 },
    #[error(
        "unsupported ALAC residual precision at {depth} bits with {shift} low bits and {channels} channels"
    )]
    ResidualWidth { depth: u8, shift: u8, channels: u8 },
    #[error("ALAC element length {samples} outside 1..={max}")]
    PacketLength { samples: u32, max: u32 },
    #[error("ALAC element has {actual} samples per channel, expected {expected}")]
    SampleMismatch { expected: u32, actual: u32 },
    #[error("unsupported ALAC prediction mode {0}")]
    UnsupportedPrediction(u8),
    #[error("zero ALAC predictor quantization shift")]
    Quantization,
    #[error("invalid ALAC matrix shift {0} for a weighted pair")]
    MixShift(u8),
    #[error("zero ALAC Rice limit in a compressed element")]
    RiceLimit,
    #[error("ALAC zero run of {run} exceeds {remaining} remaining samples")]
    ZeroRun { run: u32, remaining: u32 },
    #[error("ALAC post-run residual exceeds the unsigned code range")]
    ResidualOverflow,
    #[error("reconstructed ALAC sample {sample} in channel {channel} exceeds {depth} bits")]
    PcmRange { channel: u8, sample: u32, depth: u8 },
}

impl AlacError {
    /// Recognized syntax outside this implementation's capabilities.
    /// An unsupported configuration must not be diagnosed as damaged data.
    pub const fn is_unsupported(&self) -> bool {
        matches!(
            self,
            Self::Version(_)
                | Self::LayoutVersionFlags(_)
                | Self::LayoutTag(_)
                | Self::PacketChannelLimit(_)
                | Self::PacketSampleLimit(_)
                | Self::ElementLimit
                | Self::UnsupportedElement(_)
                | Self::UnsupportedPrediction(_)
                | Self::ResidualWidth { .. }
        )
    }
}

impl Diagnostic for AlacError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Wire(ref source) => return source.diagnostic(),
            Self::FrameLength => reason!("alac.frame_length"),
            Self::Version(version) => reason!("alac.version", version),
            Self::BitDepth(bits) => reason!("alac.bit_depth", bits),
            Self::ChannelCount => reason!("alac.channel_count"),
            Self::SampleRate => reason!("alac.sample_rate"),
            Self::LayoutSize(bytes) => reason!("alac.layout_size", bytes),
            Self::LayoutId => reason!("alac.layout_id"),
            Self::LayoutVersionFlags(value) => reason!("alac.layout_version_flags", value),
            Self::LayoutTag(tag) => reason!("alac.layout_tag", tag),
            Self::LayoutReserved { field, value } => reason!("alac.layout_reserved", field, value),
            Self::LayoutMismatch { channels, layout } => {
                reason!("alac.layout_mismatch", channels, layout)
            }
            Self::PacketChannelLimit(channels) => reason!("alac.packet_channel_limit", channels),
            Self::PacketSampleLimit(samples) => reason!("alac.packet_sample_limit", samples),
            Self::ElementLimit => reason!("alac.element_limit"),
            Self::UnsupportedElement(kind) => {
                reason!("alac.unsupported_element", kind = u8::from(kind))
            }
            Self::PacketChannels { expected, actual } => {
                reason!("alac.packet_channels", expected, actual)
            }
            Self::ReservedHeader => reason!("alac.reserved_header"),
            Self::ShiftedBytes(bytes) => reason!("alac.shifted_bytes", bytes),
            Self::EscapeShift => reason!("alac.escape_shift"),
            Self::InvalidLowPlane { depth, shift } => {
                reason!("alac.invalid_low_plane", depth, shift)
            }
            Self::ResidualWidth {
                depth,
                shift,
                channels,
            } => reason!("alac.residual_width", depth, shift, channels),
            Self::PacketLength { samples, max } => reason!("alac.packet_length", samples, max),
            Self::SampleMismatch { expected, actual } => {
                reason!("alac.sample_mismatch", expected, actual)
            }
            Self::UnsupportedPrediction(mode) => reason!("alac.prediction_mode", mode),
            Self::Quantization => reason!("alac.quantization"),
            Self::MixShift(shift) => reason!("alac.mix_shift", shift),
            Self::RiceLimit => reason!("alac.rice_limit"),
            Self::ZeroRun { run, remaining } => reason!("alac.zero_run", run, remaining),
            Self::ResidualOverflow => reason!("alac.residual_overflow"),
            Self::PcmRange {
                channel,
                sample,
                depth,
            } => reason!("alac.pcm_range", channel, sample, depth),
        })
    }
}
