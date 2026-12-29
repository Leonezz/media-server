//! Shared AAC and USAC transform syntax. The transmitted sequence is
//! independent of the preceding window. A decoder can resolve a transition
//! such as STOP_START once it has the prior state.

use crate::mpeg4_configuration::audio_specific_config::sampling_frequency_index::KnownFrequencyIndex;

/// 2-bit transform window sequence selector in ics_info().
#[derive(Clone, Copy, Debug, PartialEq, Eq, wire_codec::InspectLabel)]
#[inspect(
    rename_all = "SCREAMING_SNAKE_CASE",
    table = "aac.window_sequence",
    spec = media_standards::ISO_14496_3_2019,
    clause = "4.5.2"
)]
pub enum WindowSequence {
    /// Single long MDCT block (1024/960/768 or 512/480 samples).
    #[inspect(value = 0)]
    OnlyLong,
    /// Long-to-short transition window.
    #[inspect(value = 1)]
    LongStart,
    /// Eight consecutive short MDCT blocks (128, 120 or 96 samples each).
    #[inspect(value = 2)]
    EightShort,
    /// Short-to-long transition window.
    #[inspect(value = 3)]
    LongStop,
}

impl WindowSequence {
    pub(crate) const BY_CODE: [Self; 4] = [
        Self::OnlyLong,
        Self::LongStart,
        Self::EightShort,
        Self::LongStop,
    ];
}

/// Signalled MDCT window shape, excluding low-delay profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, wire_codec::InspectLabel)]
#[inspect(table = "aac.window_shape", spec = media_standards::ISO_14496_3_2019, clause = "4.5.2")]
pub enum TransformShape {
    #[inspect(value = 0)]
    Sine,
    #[inspect(value = 1)]
    KaiserBessel,
}

impl TransformShape {
    pub(crate) const BY_CODE: [Self; 2] = [Self::Sine, Self::KaiserBessel];
}

/// Window indices in each scalefactor group. The MSB joins windows
/// zero and one. Long transforms have no grouping field.
#[cfg(feature = "decode")]
pub(crate) fn window_groups(grouping: Option<u8>) -> impl Iterator<Item = std::ops::Range<usize>> {
    let count = if grouping.is_some() { 8 } else { 1 };
    let mask = grouping.unwrap_or(0);
    let mut start = 0;
    (1..=count).filter_map(move |end| {
        if end == count || mask & (1 << (7 - end)) == 0 {
            Some(std::mem::replace(&mut start, end)..end)
        } else {
            None
        }
    })
}

/// ISO/IEC 14496-3, Tables 4.73–4.85. Band starts exclude the end of
/// the transform. Shorter transforms keep the prefix below that endpoint.
pub(crate) fn band_starts(
    rate: KnownFrequencyIndex,
    short: bool,
    lines: usize,
) -> &'static [usize] {
    use KnownFrequencyIndex::*;
    let (long, small) = match rate {
        F96000 | F88200 => (LONG_96, SHORT_96),
        F64000 => (LONG_64, SHORT_96),
        F48000 | F44100 => (LONG_48, SHORT_48),
        F32000 => (LONG_32, SHORT_48),
        F24000 | F22050 => (LONG_24, SHORT_24),
        F16000 | F12000 | F11025 => (LONG_16, SHORT_16),
        F8000 | F7350 => (LONG_8, SHORT_8),
    };
    let starts = if short { small } else { long };
    &starts[..starts.partition_point(|&start| start < lines)]
}

const LONG_96: &[usize] = &[
    0, 4, 8, 12, 16, 20, 24, 28, 32, 36, 40, 44, 48, 52, 56, 64, 72, 80, 88, 96, 108, 120, 132,
    144, 156, 172, 188, 212, 240, 276, 320, 384, 448, 512, 576, 640, 704, 768, 832, 896, 960,
];
const LONG_64: &[usize] = &[
    0, 4, 8, 12, 16, 20, 24, 28, 32, 36, 40, 44, 48, 52, 56, 64, 72, 80, 88, 100, 112, 124, 140,
    156, 172, 192, 216, 240, 268, 304, 344, 384, 424, 464, 504, 544, 584, 624, 664, 704, 744, 784,
    824, 864, 904, 944, 984,
];
const LONG_32: &[usize] = &[
    0, 4, 8, 12, 16, 20, 24, 28, 32, 36, 40, 48, 56, 64, 72, 80, 88, 96, 108, 120, 132, 144, 160,
    176, 196, 216, 240, 264, 292, 320, 352, 384, 416, 448, 480, 512, 544, 576, 608, 640, 672, 704,
    736, 768, 800, 832, 864, 896, 928, 960, 992,
];
const LONG_48: &[usize] = LONG_32.split_at(49).0;
const LONG_24: &[usize] = &[
    0, 4, 8, 12, 16, 20, 24, 28, 32, 36, 40, 44, 52, 60, 68, 76, 84, 92, 100, 108, 116, 124, 136,
    148, 160, 172, 188, 204, 220, 240, 260, 284, 308, 336, 364, 396, 432, 468, 508, 552, 600, 652,
    704, 768, 832, 896, 960,
];
const LONG_16: &[usize] = &[
    0, 8, 16, 24, 32, 40, 48, 56, 64, 72, 80, 88, 100, 112, 124, 136, 148, 160, 172, 184, 196, 212,
    228, 244, 260, 280, 300, 320, 344, 368, 396, 424, 456, 492, 532, 572, 616, 664, 716, 772, 832,
    896, 960,
];
const LONG_8: &[usize] = &[
    0, 12, 24, 36, 48, 60, 72, 84, 96, 108, 120, 132, 144, 156, 172, 188, 204, 220, 236, 252, 268,
    288, 308, 328, 348, 372, 396, 420, 448, 476, 508, 544, 580, 620, 664, 712, 764, 820, 880, 944,
];
const SHORT_96: &[usize] = &[0, 4, 8, 12, 16, 20, 24, 32, 40, 48, 64, 92];
const SHORT_48: &[usize] = &[0, 4, 8, 12, 16, 20, 28, 36, 44, 56, 68, 80, 96, 112];
const SHORT_24: &[usize] = &[0, 4, 8, 12, 16, 20, 24, 28, 36, 44, 52, 64, 76, 92, 108];
const SHORT_16: &[usize] = &[0, 4, 8, 12, 16, 20, 24, 28, 32, 40, 48, 60, 72, 88, 108];
const SHORT_8: &[usize] = &[0, 4, 8, 12, 16, 20, 24, 28, 36, 44, 52, 60, 72, 88, 108];
