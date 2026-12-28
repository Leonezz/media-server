//! Optional compile-time process CPU overhead telemetry (`cpu-stats`) and
//! on-demand `SIGPROF` call-stack flamegraph profiler (`cpu-profiling`).

#[cfg(all(unix, feature = "cpu-profiling"))]
mod classifier;
#[cfg(all(unix, feature = "cpu-profiling"))]
mod firefox;
mod models;
mod profiler;
mod sampler;

pub use models::{
    CpuFunctionHotspot, CpuModuleShare, CpuOverheadSnapshot, CpuProfileReport,
    CpuProfilingUnavailable, CpuThreadShare, ObservabilityCapabilities,
};
pub use profiler::capture_cpu_profile;
pub use sampler::CpuSampler;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_match_cfg() {
        let caps = ObservabilityCapabilities::current();
        assert_eq!(
            caps.cpu_stats,
            cfg!(all(feature = "cpu-stats", any(unix, windows)))
        );
        assert_eq!(
            caps.cpu_profiling,
            cfg!(all(unix, feature = "cpu-profiling"))
        );
        assert_eq!(caps.otlp, cfg!(feature = "otlp"));
        let serialized = serde_json::to_value(caps).unwrap();
        assert_eq!(serialized["cpu_profiling"], caps.cpu_profiling);
        if !cfg!(unix) {
            assert_eq!(
                serialized["cpu_profiling_unavailable"],
                "unsupported_platform"
            );
        } else if !cfg!(feature = "cpu-profiling") {
            assert_eq!(serialized["cpu_profiling_unavailable"], "feature_disabled");
        } else {
            assert!(serialized.get("cpu_profiling_unavailable").is_none());
        }
        let noop = crate::ObservabilityHub::noop().capabilities();
        assert!(!noop.cpu_stats && !noop.cpu_profiling);
        assert_eq!(
            noop.cpu_profiling_unavailable,
            Some(CpuProfilingUnavailable::Inactive)
        );
    }

    #[cfg(feature = "enabled")]
    #[test]
    fn noop_hub_does_not_start_a_process_profiler() {
        let result = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(crate::ObservabilityHub::noop().capture_cpu_profile(1, 99));
        assert!(matches!(
            result,
            Err(crate::ObservabilityError::ProfilingUnavailable(
                CpuProfilingUnavailable::Inactive
            ))
        ));
    }

    #[cfg(all(feature = "enabled", not(all(unix, feature = "cpu-profiling"))))]
    #[test]
    fn unavailable_backend_matches_active_hub_and_direct_capture() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let hub = crate::ObservabilityHub::with_defaults();
        let reason = hub.capabilities().cpu_profiling_unavailable.unwrap();
        // No timer is enabled. An unavailable backend must never start a
        // sampling window or hand work to a worker.
        for result in [
            rt.block_on(hub.capture_cpu_profile(60, 999)),
            rt.block_on(capture_cpu_profile(None, 60, 999)),
        ] {
            assert!(matches!(result,
                Err(crate::ObservabilityError::ProfilingUnavailable(r)) if r == reason
            ));
        }
    }

    #[test]
    fn inactive_sampling_is_absent() {
        assert!(
            crate::ObservabilityHub::noop()
                .sample_cpu()
                .unwrap()
                .is_none()
        );
        #[cfg(not(feature = "cpu-stats"))]
        assert!(
            crate::ObservabilityHub::with_defaults()
                .sample_cpu()
                .unwrap()
                .is_none()
        );
    }

    #[cfg(all(feature = "cpu-stats", any(unix, windows)))]
    #[test]
    fn cpu_sampler_returns_valid_snapshot() {
        let sampler = CpuSampler::new();
        std::thread::sleep(std::time::Duration::from_millis(260));
        let snap = sampler.sample().expect("cpu-stats enabled");
        assert!(snap.logical_cores >= 1);
        assert!(snap.rss_bytes > 0);
    }
}
