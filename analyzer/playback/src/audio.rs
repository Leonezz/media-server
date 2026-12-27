//! Observable properties of decoded audio. The layout follows the interleaved
//! samples, including channels whose location is unknown.
use std::{ops::Range, sync::Arc};

use analyzer_core::FrameId;

/// Adjacent timestamps may be rounded in opposite directions by half a
/// source tick. Allow for the final microsecond conversion, but never join
/// across a whole missing packet, even with a very coarse source clock.
pub fn audio_clock_tolerance_us(tick_us: u64, packet_us: u64) -> u64 {
    tick_us
        .max(1)
        .saturating_add(1)
        .min(packet_us.saturating_sub(1) / 2)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Speaker {
    Mono,
    FrontLeft,
    FrontRight,
    FrontCenter,
    Lfe,
    SideLeft,
    SideRight,
    WideLeft,
    WideRight,
    SurroundDirectLeft,
    SurroundDirectRight,
    BackCenter,
    BackLeft,
    BackRight,
    FrontLeftOfCenter,
    FrontRightOfCenter,
    TopCenter,
    TopFrontLeft,
    TopFrontCenter,
    TopFrontRight,
    TopBackLeft,
    TopBackCenter,
    TopBackRight,
    Lfe2,
    TopSideLeft,
    TopSideRight,
    BottomFrontCenter,
    BottomFrontLeft,
    BottomFrontRight,
    DualMonoLeft,
    DualMonoRight,
    Discrete(u16),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ChannelLayout(Arc<[Speaker]>);

impl ChannelLayout {
    pub fn new(speakers: impl Into<Arc<[Speaker]>>) -> Self {
        Self(speakers.into())
    }

    pub fn speakers(&self) -> &[Speaker] {
        &self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn mono() -> Self {
        Self::new([Speaker::Mono])
    }

    pub fn stereo() -> Self {
        Self::new([Speaker::FrontLeft, Speaker::FrontRight])
    }

    pub fn surround_5_1() -> Self {
        use Speaker::*;
        Self::new([FrontLeft, FrontRight, FrontCenter, Lfe, SideLeft, SideRight])
    }

    pub fn discrete(count: u16) -> Self {
        Self((0..count).map(Speaker::Discrete).collect())
    }

    pub fn label(&self, index: usize) -> String {
        use Speaker::*;
        match self.0.get(index) {
            Some(Mono) => "M",
            Some(FrontLeft) => "FL",
            Some(FrontRight) => "FR",
            Some(FrontCenter) => "FC",
            Some(Lfe) => "LFE",
            Some(SideLeft) => "SL",
            Some(SideRight) => "SR",
            Some(WideLeft) => "WL",
            Some(WideRight) => "WR",
            Some(SurroundDirectLeft) => "SDL",
            Some(SurroundDirectRight) => "SDR",
            Some(BackCenter) => "BC",
            Some(BackLeft) => "BL",
            Some(BackRight) => "BR",
            Some(FrontLeftOfCenter) => "FLC",
            Some(FrontRightOfCenter) => "FRC",
            Some(TopCenter) => "TC",
            Some(TopFrontLeft) => "TFL",
            Some(TopFrontCenter) => "TFC",
            Some(TopFrontRight) => "TFR",
            Some(TopBackLeft) => "TBL",
            Some(TopBackCenter) => "TBC",
            Some(TopBackRight) => "TBR",
            Some(Lfe2) => "LFE2",
            Some(TopSideLeft) => "TSL",
            Some(TopSideRight) => "TSR",
            Some(BottomFrontCenter) => "BFC",
            Some(BottomFrontLeft) => "BFL",
            Some(BottomFrontRight) => "BFR",
            Some(DualMonoLeft) => "M1",
            Some(DualMonoRight) => "M2",
            Some(Discrete(n)) => return format!("Ch {}", u32::from(*n) + 1),
            None => return format!("Ch {}", index.saturating_add(1)),
        }
        .into()
    }
}

/// A physical half-open bit range in the session source. Bit zero is the
/// high bit of the first byte. A split field has one origin per fragment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioOrigin {
    pub frame_id: FrameId,
    pub bits: Range<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AudioSeries {
    pub label: String,
    /// Series sharing this axis can share a cursor, even when the first
    /// stored transform bin differs between two channels.
    pub axis: &'static str,
    pub first_index: usize,
    pub unit: &'static str,
    pub values: Vec<f32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AudioRegion {
    pub label: String,
    /// Half-open sample interval per channel in the untrimmed access unit.
    pub samples: Range<usize>,
    pub fields: Vec<(&'static str, String)>,
    pub sources: Vec<AudioOrigin>,
    pub series: Vec<AudioSeries>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AudioProbe {
    pub title: &'static str,
    pub fields: Vec<(&'static str, String)>,
    pub regions: Vec<AudioRegion>,
    pub sources: Vec<AudioOrigin>,
}
