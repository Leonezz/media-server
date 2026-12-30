use std::{fmt::Debug, num::NonZeroU64};

pub mod audio;
pub mod errors;
pub mod video;

#[derive(Clone, Copy, Eq)]
pub struct MediaFrameTimestamp {
    pub(self) presentation_timestamp_nano: u64,
    pub(self) decode_timestamp_nano: u64,
    decode_duration_ns: Option<NonZeroU64>,
}

// Timestamp equality compares instants. A duration supplied by a demuxer
// refines the end of a sample without changing either instant.
impl PartialEq for MediaFrameTimestamp {
    fn eq(&self, other: &Self) -> bool {
        self.pts() == other.pts() && self.dts() == other.dts()
    }
}

impl MediaFrameTimestamp {
    pub fn new(pts_nano: u64, dts_nano: u64) -> Self {
        Self {
            presentation_timestamp_nano: pts_nano,
            decode_timestamp_nano: dts_nano,
            decode_duration_ns: None,
        }
    }

    /// Source decode duration for a sample without a continuous successor.
    /// A known following DTS takes precedence.
    pub fn with_decode_duration_ns(mut self, duration: Option<NonZeroU64>) -> Self {
        self.decode_duration_ns = duration;
        self
    }

    pub fn decode_duration_ns(&self) -> Option<NonZeroU64> {
        self.decode_duration_ns
    }

    /// Move both clocks together. Only a translation preserves the source
    /// interval. Independent timestamp edits discard it.
    pub fn set_timestamps(&mut self, pts_nano: u64, dts_nano: u64) -> &mut Self {
        if i128::from(pts_nano) - i128::from(self.pts())
            != i128::from(dts_nano) - i128::from(self.dts())
        {
            self.decode_duration_ns = None;
        }
        self.presentation_timestamp_nano = pts_nano;
        self.decode_timestamp_nano = dts_nano;
        self
    }

    pub fn with_timestamp_nano(ts: u64) -> Self {
        Self::new(ts, ts)
    }

    pub fn with_timestamp_ms(ts: u64) -> Self {
        let ts = ts.saturating_mul(1_000_000);
        Self::with_timestamp_nano(ts)
    }

    pub fn set_pts(&mut self, pts_nano: u64) -> &mut Self {
        self.set_timestamps(pts_nano, self.dts())
    }

    pub fn set_pts_ms(&mut self, pts_ms: u64) -> &mut Self {
        let ts = pts_ms.saturating_mul(1_000_000);
        self.set_pts(ts)
    }

    pub fn set_dts(&mut self, dts_nano: u64) -> &mut Self {
        self.set_timestamps(self.pts(), dts_nano)
    }

    pub fn set_dts_ms(&mut self, dts_ms: u64) -> &mut Self {
        let ts = dts_ms.saturating_mul(1_000_000);
        self.set_dts(ts)
    }

    pub fn apply_offset_nano(&mut self, cts_nano: u64) -> &mut Self {
        self.set_pts(self.pts().saturating_add(cts_nano))
    }

    pub fn apply_offset_ms(&mut self, cts_ms: u64) -> &mut Self {
        let ts = cts_ms.saturating_mul(1_000_000);
        self.apply_offset_nano(ts)
    }

    pub fn pts(&self) -> u64 {
        self.presentation_timestamp_nano
    }

    pub fn pts_ms(&self) -> u64 {
        self.pts() / 1_000_000
    }

    pub fn dts(&self) -> u64 {
        self.decode_timestamp_nano
    }

    pub fn dts_ms(&self) -> u64 {
        self.dts() / 1_000_000
    }

    pub fn to_debug_str(&self) -> String {
        format!(
            "pts nano: {}, dts nano: {}",
            self.presentation_timestamp_nano, self.decode_timestamp_nano
        )
    }
}

impl Debug for MediaFrameTimestamp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.to_debug_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameType {
    SequenceStart,
    CodedFrames,
    KeyFrame,
    SequenceEnd,
}

#[cfg(test)]
mod tests {
    use super::MediaFrameTimestamp;

    #[test]
    fn decode_duration_survives_only_clock_translations() {
        let duration = std::num::NonZeroU64::new(40_000_000);
        let times = MediaFrameTimestamp::new(40_000_000, 80_000_000);
        let mut ts = times.with_decode_duration_ns(duration);
        assert_eq!(ts, times);
        ts.set_pts_ms(40).set_dts_ms(80).apply_offset_ms(0);
        assert_eq!(ts.decode_duration_ns(), duration);
        ts.set_timestamps(0, 40_000_000)
            .set_timestamps(40_000_000, 80_000_000);
        assert_eq!(ts.decode_duration_ns(), duration);
        let original = || ts;
        assert_eq!(original().set_pts(0).decode_duration_ns(), None);
        assert_eq!(original().set_dts_ms(81).decode_duration_ns(), None);
        assert_eq!(original().apply_offset_nano(1).decode_duration_ns(), None);
        assert_eq!(original().apply_offset_ms(1).decode_duration_ns(), None);
        ts.set_timestamps(0, 0);
        assert_eq!(ts.decode_duration_ns(), None);
    }

    #[test]
    fn extreme_timestamps_saturate_without_panic() {
        let mut ts = MediaFrameTimestamp::with_timestamp_ms(u64::MAX);
        assert_eq!(ts.pts(), u64::MAX);
        assert_eq!(ts.dts(), u64::MAX);
        assert_eq!(ts.pts_ms(), u64::MAX / 1_000_000);
        assert_eq!(ts.dts_ms(), u64::MAX / 1_000_000);

        ts.set_pts_ms(u64::MAX);
        ts.set_dts_ms(u64::MAX);
        ts.apply_offset_nano(u64::MAX);
        ts.apply_offset_ms(u64::MAX);
        assert_eq!(ts.pts(), u64::MAX);
        assert_eq!(ts.dts(), u64::MAX);
    }
}
