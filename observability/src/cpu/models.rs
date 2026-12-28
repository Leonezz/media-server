use serde::{Deserialize, Serialize};

/// The reason an authorized caller cannot start a stack sampling session.
/// Enabling a Cargo feature cannot install a missing platform backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum CpuProfilingUnavailable {
    #[error("CPU profiling is disabled for this instance")]
    Inactive,
    #[error("cpu-profiling feature is not enabled in this build")]
    FeatureDisabled,
    #[error("CPU stack sampling is unavailable on this platform")]
    UnsupportedPlatform,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct ObservabilityCapabilities {
    pub prometheus: bool,
    pub cpu_stats: bool,
    pub cpu_profiling: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_profiling_unavailable: Option<CpuProfilingUnavailable>,
    pub otlp: bool,
}

impl ObservabilityCapabilities {
    pub const fn current() -> Self {
        Self::for_instance(true)
    }

    pub(crate) const fn for_instance(active: bool) -> Self {
        let cpu_profiling_unavailable = if active {
            super::profiler::UNAVAILABLE
        } else {
            Some(CpuProfilingUnavailable::Inactive)
        };
        Self {
            prometheus: cfg!(feature = "prometheus"),
            cpu_stats: active && cfg!(all(feature = "cpu-stats", any(unix, windows))),
            cpu_profiling: cpu_profiling_unavailable.is_none(),
            cpu_profiling_unavailable,
            otlp: cfg!(feature = "otlp"),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct CpuOverheadSnapshot {
    /// Total process CPU utilization across all cores (`0.0 .. logical_cores * 100.0`).
    pub total_cpu_pct: f64,
    /// Process CPU utilization normalized across logical cores (`0.0 .. 100.0`).
    pub normalized_cpu_pct: f64,
    /// User-space CPU `%` (codecs, SRTP/DTLS crypto, RTP packetization, muxing).
    pub user_cpu_pct: f64,
    /// Kernel-space CPU `%` (UDP/TCP socket syscalls, kqueue/epoll).
    pub system_cpu_pct: f64,
    /// Cumulative user CPU milliseconds consumed since process start.
    pub user_time_ms: u64,
    /// Cumulative kernel CPU milliseconds consumed since process start.
    pub system_time_ms: u64,
    /// Current resident set size (RSS) in bytes.
    pub rss_bytes: u64,
    /// Peak resident set size (`ru_maxrss`) in bytes.
    pub peak_rss_bytes: u64,
    /// Current OS thread count in this process (`0` if unavailable on platform).
    pub thread_count: usize,
    /// Voluntary context switches per second (I/O / channel waits).
    pub voluntary_csw_per_sec: f64,
    /// Involuntary context switches per second (preemption under CPU contention).
    pub involuntary_csw_per_sec: f64,
    /// Logical CPU core count on host.
    pub logical_cores: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct CpuModuleShare {
    pub module: String,
    pub label: String,
    pub samples: u64,
    pub pct: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct CpuFunctionHotspot {
    pub symbol: String,
    pub module: String,
    pub self_samples: u64,
    pub self_pct: f64,
    pub cumulative_samples: u64,
    pub cumulative_pct: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct CpuThreadShare {
    pub thread_name: String,
    pub samples: u64,
    pub pct: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct CpuProfileReport {
    pub captured_at_unix_ms: u64,
    pub duration_ms: u64,
    pub frequency_hz: u32,
    pub total_samples: u64,
    pub idle: bool,
    pub cpu_before: Option<CpuOverheadSnapshot>,
    pub cpu_after: Option<CpuOverheadSnapshot>,
    pub module_breakdown: Vec<CpuModuleShare>,
    pub top_functions: Vec<CpuFunctionHotspot>,
    pub thread_breakdown: Vec<CpuThreadShare>,
    /// Interactive Inferno SVG flamegraph (`width="100%"` fluid layout; empty when `total_samples == 0`).
    pub flamegraph_svg: String,
    /// Collapsed stack format compatible with Speedscope, FlameGraph & Pyroscope.
    pub folded_stacks: String,
    /// Native Mozilla Firefox Profiler (`profiler.firefox.com`) processed profile JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firefox_profile: Option<serde_json::Value>,
}
