//! Optional provenance of an encoded sample, independent of playback retiming.
//! Kept off MediaFrame so normal delivery does not retain capture state.

use std::num::NonZeroU32;

/// Source clock before any edit, session alignment or presentation offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SampleClock {
    pub timescale: NonZeroU32,
    pub dts: u64,
    pub composition_offset: i64,
    pub duration: u32,
}

impl SampleClock {
    pub fn pts(self) -> i128 {
        i128::from(self.dts) + i128::from(self.composition_offset)
    }
}

/// Location relative to the beginning of the enclosing source unit, including its header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SourceSpan {
    pub offset: u64,
    pub size: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SamplePayload {
    /// Original decoder configuration in the initialization unit.
    Description(SourceSpan),
    /// Effective configuration assembled from parameter sets, without a contiguous encoding.
    InBand,
    /// Original encoded sample in its media unit.
    Data {
        span: SourceSpan,
        clock: SampleClock,
    },
}

/// A track is scoped to one initialization. Its generation advances whenever
/// the decoder must consume a new configuration, including in-band updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SampleSource {
    pub track_id: u32,
    pub description_index: u32,
    pub generation: u64,
    pub payload: SamplePayload,
}
