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
        })
    }
}
