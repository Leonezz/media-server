//! Validated CMAF packager configuration and builder.

use std::time::Duration;

use thiserror::Error;

use mp4_adapter::{cenc::CencProtectionConfig, cmaf::CmafSegmenterConfig, errors::Mp4AdapterError};

const DEFAULT_WINDOW_SEGMENTS: usize = 6;
const DEFAULT_MAX_PACKAGERS: usize = 256;
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_EOS_GRACE: Duration = Duration::from_secs(15);
const DEFAULT_INIT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_BLOCK_TIMEOUT: Duration = Duration::from_secs(6);
const MAX_SEGMENT_CEILING_NS: u64 = 300_000_000_000;

/// Maximum valid [`CmafPackagerConfig::init_timeout`] (1 hour).
pub const MAX_CMAF_INIT_TIMEOUT: Duration = Duration::from_millis(3_600_000);
/// Maximum valid [`CmafPackagerConfig::block_timeout`] (1 hour).
pub const MAX_CMAF_BLOCK_TIMEOUT: Duration = Duration::from_millis(3_600_000);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum CmafPackagerConfigError {
    #[error("expected between 2 and 128 segments in CMAF sliding window")]
    InvalidWindowSegments,
    #[error("expected max_packagers >= 1")]
    InvalidMaxPackagers,
    #[error("expected target segment duration between 500ms and 60000ms")]
    InvalidTargetSegmentDuration,
    #[error("expected max segment duration between 200ms and 300000ms")]
    InvalidMaxSegmentDuration,
    #[error("expected part target duration >= 50ms and strictly less than target segment duration")]
    InvalidPartTargetDuration,
    #[error("expected CMAF idle timeout between 2 * target segment duration and 86400000ms")]
    InvalidIdleTimeout,
    #[error("expected CMAF EOS grace <= 3600000ms")]
    InvalidEosGrace,
    #[error("expected init_timeout > 0 and <= 3600000ms")]
    InvalidInitTimeout,
    #[error("expected block_timeout > 0 and <= 3600000ms")]
    InvalidBlockTimeout,
}

impl CmafPackagerConfigError {
    pub const fn reason(&self) -> &'static str {
        match self {
            Self::InvalidWindowSegments => {
                "expected between 2 and 128 segments in CMAF sliding window"
            }
            Self::InvalidMaxPackagers => "expected max_packagers >= 1",
            Self::InvalidTargetSegmentDuration => {
                "expected target segment duration between 500ms and 60000ms"
            }
            Self::InvalidMaxSegmentDuration => {
                "expected max segment duration between 200ms and 300000ms"
            }
            Self::InvalidPartTargetDuration => {
                "expected part target duration >= 50ms and strictly less than target segment duration"
            }
            Self::InvalidIdleTimeout => {
                "expected CMAF idle timeout between 2 * target segment duration and 86400000ms"
            }
            Self::InvalidEosGrace => "expected CMAF EOS grace <= 3600000ms",
            Self::InvalidInitTimeout => "expected init_timeout > 0 and <= 3600000ms",
            Self::InvalidBlockTimeout => "expected block_timeout > 0 and <= 3600000ms",
        }
    }
}

/// Validated CMAF packager configuration. Private fields guarantee that every constructed
/// instance satisfies sliding-window, part/segment duration, timeout, and capacity invariants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmafPackagerConfig {
    window_segments: usize,
    max_packagers: usize,
    idle_timeout: Duration,
    eos_grace: Duration,
    init_timeout: Duration,
    block_timeout: Duration,
    segmenter: CmafSegmenterConfig,
    cenc: Option<CencProtectionConfig>,
    key_uri: Option<String>,
}

impl Default for CmafPackagerConfig {
    fn default() -> Self {
        Self {
            window_segments: DEFAULT_WINDOW_SEGMENTS,
            max_packagers: DEFAULT_MAX_PACKAGERS,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            eos_grace: DEFAULT_EOS_GRACE,
            init_timeout: DEFAULT_INIT_TIMEOUT,
            block_timeout: DEFAULT_BLOCK_TIMEOUT,
            segmenter: CmafSegmenterConfig::default(),
            cenc: None,
            key_uri: None,
        }
    }
}

impl CmafPackagerConfig {
    pub fn try_new(
        window_segments: usize,
        max_packagers: usize,
        idle_timeout: Duration,
        eos_grace: Duration,
        init_timeout: Duration,
        block_timeout: Duration,
        segmenter: CmafSegmenterConfig,
    ) -> Result<Self, CmafPackagerConfigError> {
        if !(2..=128).contains(&window_segments) {
            return Err(CmafPackagerConfigError::InvalidWindowSegments);
        }
        if max_packagers == 0 {
            return Err(CmafPackagerConfigError::InvalidMaxPackagers);
        }
        let target_ns = segmenter.target_segment_duration_ns;
        if !(500_000_000..=60_000_000_000).contains(&target_ns) {
            return Err(CmafPackagerConfigError::InvalidTargetSegmentDuration);
        }
        let max_seg_ns = segmenter.max_segment_duration_ns;
        if !(200_000_000..=MAX_SEGMENT_CEILING_NS).contains(&max_seg_ns)
            || max_seg_ns < segmenter.min_segment_duration_ns
        {
            return Err(CmafPackagerConfigError::InvalidMaxSegmentDuration);
        }
        let part_ns = segmenter.part_target_duration_ns;
        if part_ns < 50_000_000 || part_ns >= target_ns {
            return Err(CmafPackagerConfigError::InvalidPartTargetDuration);
        }
        let min_idle_ns = target_ns.saturating_mul(2);
        if idle_timeout < Duration::from_nanos(min_idle_ns)
            || idle_timeout > Duration::from_millis(86_400_000)
        {
            return Err(CmafPackagerConfigError::InvalidIdleTimeout);
        }
        if eos_grace > Duration::from_millis(3_600_000) {
            return Err(CmafPackagerConfigError::InvalidEosGrace);
        }
        if init_timeout.is_zero() || init_timeout > MAX_CMAF_INIT_TIMEOUT {
            return Err(CmafPackagerConfigError::InvalidInitTimeout);
        }
        if block_timeout.is_zero() || block_timeout > MAX_CMAF_BLOCK_TIMEOUT {
            return Err(CmafPackagerConfigError::InvalidBlockTimeout);
        }
        Ok(Self {
            window_segments,
            max_packagers,
            idle_timeout,
            eos_grace,
            init_timeout,
            block_timeout,
            segmenter,
            cenc: None,
            key_uri: None,
        })
    }

    pub fn with_cenc(
        mut self,
        cenc: CencProtectionConfig,
        key_uri: Option<String>,
    ) -> Result<Self, Mp4AdapterError> {
        cenc.validate()?;
        self.cenc = Some(cenc);
        self.key_uri = key_uri;
        Ok(self)
    }

    #[inline]
    pub fn cenc(&self) -> Option<&CencProtectionConfig> {
        self.cenc.as_ref()
    }

    #[inline]
    pub fn key_uri(&self) -> Option<&str> {
        self.key_uri.as_deref()
    }

    pub fn builder() -> CmafPackagerConfigBuilder {
        CmafPackagerConfigBuilder::default()
    }

    #[inline]
    pub const fn window_segments(&self) -> usize {
        self.window_segments
    }

    #[inline]
    pub const fn max_packagers(&self) -> usize {
        self.max_packagers
    }

    #[inline]
    pub const fn idle_timeout(&self) -> Duration {
        self.idle_timeout
    }

    #[inline]
    pub const fn eos_grace(&self) -> Duration {
        self.eos_grace
    }

    #[inline]
    pub const fn init_timeout(&self) -> Duration {
        self.init_timeout
    }

    #[inline]
    pub const fn block_timeout(&self) -> Duration {
        self.block_timeout
    }

    #[inline]
    pub const fn segmenter(&self) -> CmafSegmenterConfig {
        self.segmenter
    }
}

#[derive(Debug, Clone)]
pub struct CmafPackagerConfigBuilder {
    window_segments: usize,
    max_packagers: usize,
    idle_timeout: Duration,
    eos_grace: Duration,
    init_timeout: Duration,
    block_timeout: Duration,
    segmenter: CmafSegmenterConfig,
}

impl Default for CmafPackagerConfigBuilder {
    fn default() -> Self {
        let defaults = CmafPackagerConfig::default();
        Self {
            window_segments: defaults.window_segments,
            max_packagers: defaults.max_packagers,
            idle_timeout: defaults.idle_timeout,
            eos_grace: defaults.eos_grace,
            init_timeout: defaults.init_timeout,
            block_timeout: defaults.block_timeout,
            segmenter: defaults.segmenter,
        }
    }
}

impl CmafPackagerConfigBuilder {
    pub fn window_segments(mut self, window_segments: usize) -> Self {
        self.window_segments = window_segments;
        self
    }

    pub fn max_packagers(mut self, max_packagers: usize) -> Self {
        self.max_packagers = max_packagers;
        self
    }

    pub fn idle_timeout(mut self, idle_timeout: Duration) -> Self {
        self.idle_timeout = idle_timeout;
        self
    }

    pub fn eos_grace(mut self, eos_grace: Duration) -> Self {
        self.eos_grace = eos_grace;
        self
    }

    pub fn init_timeout(mut self, init_timeout: Duration) -> Self {
        self.init_timeout = init_timeout;
        self
    }

    pub fn block_timeout(mut self, block_timeout: Duration) -> Self {
        self.block_timeout = block_timeout;
        self
    }

    pub fn segmenter(mut self, segmenter: CmafSegmenterConfig) -> Self {
        self.segmenter = segmenter;
        self
    }

    pub fn build(self) -> Result<CmafPackagerConfig, CmafPackagerConfigError> {
        CmafPackagerConfig::try_new(
            self.window_segments,
            self.max_packagers,
            self.idle_timeout,
            self.eos_grace,
            self.init_timeout,
            self.block_timeout,
            self.segmenter,
        )
    }
}
