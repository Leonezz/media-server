//! Optional compile-time process CPU overhead telemetry (`cpu-stats`) and
//! on-demand `SIGPROF` call-stack flamegraph profiler (`cpu-profiling`).

#[cfg(feature = "cpu-profiling")]
mod classifier;
#[cfg(feature = "cpu-profiling")]
mod firefox;
mod models;
mod profiler;
mod sampler;

pub use models::{
    CpuFunctionHotspot, CpuModuleShare, CpuOverheadSnapshot, CpuProfileReport, CpuThreadShare,
    ObservabilityCapabilities,
};
pub use profiler::capture_cpu_profile;
pub use sampler::CpuSampler;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_match_cfg() {
        let caps = ObservabilityCapabilities::current();
        assert_eq!(caps.cpu_stats, cfg!(feature = "cpu-stats"));
        assert_eq!(caps.cpu_profiling, cfg!(feature = "cpu-profiling"));
    }

    #[cfg(feature = "cpu-profiling")]
    #[test]
    fn noop_hub_does_not_start_a_process_profiler() {
        let result = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(crate::ObservabilityHub::noop().capture_cpu_profile(1, 99));
        assert!(matches!(
            result,
            Err(crate::ObservabilityError::ProfilingDisabled)
        ));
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

    #[cfg(all(feature = "cpu-stats", unix))]
    #[test]
    fn cpu_sampler_returns_valid_snapshot() {
        let sampler = CpuSampler::new();
        std::thread::sleep(std::time::Duration::from_millis(260));
        let snap = sampler.sample().expect("cpu-stats enabled");
        assert!(snap.logical_cores >= 1);
        assert!(snap.rss_bytes > 0);
    }
}
