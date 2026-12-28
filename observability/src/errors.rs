use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum ObservabilityError {
    #[error("metrics runtime has not started")]
    RecorderNotStarted,
    #[context]
    #[error("prometheus recorder installation failed")]
    RecorderInstall,
    #[context]
    #[error("could not initialize the OTLP HTTP client")]
    OtlpClient,
    #[context]
    #[error("could not initialize the OTLP exporter")]
    OtlpExporter,
    #[context]
    #[error("OTLP startup worker failed")]
    OtlpStartupWorker,
    #[context]
    #[error("OTLP shutdown worker failed")]
    OtlpShutdownWorker,
    #[context]
    #[error("could not drain the OTLP provider")]
    OtlpShutdown,
    #[context]
    #[error("could not read process CPU usage")]
    CpuUsage,
    #[error("CPU sampler lock poisoned")]
    CpuSamplerPoisoned,
    #[error("{0}")]
    ProfilingUnavailable(crate::cpu::CpuProfilingUnavailable),
    #[error("another cpu profile capture is already in progress")]
    ProfilingBusy,
    #[context]
    #[error("could not start CPU sampling")]
    ProfileStart,
    #[context]
    #[error("could not build CPU profile")]
    ProfileReport,
    #[context]
    #[error("CPU profile worker failed")]
    ProfileWorker,
    #[context]
    #[error("could not render CPU flamegraph")]
    ProfileSvg,
    #[context]
    #[error("could not serialize Firefox CPU profile")]
    ProfileFirefox,
}

impl Diagnostic for ObservabilityError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::RecorderNotStarted => reason!("metrics.not_started"),
            Self::RecorderInstall(source) => source.diagnostic_or("metrics.install"),
            Self::OtlpClient(source) => source.diagnostic_or("otlp.http_client"),
            Self::OtlpExporter(source) => source.diagnostic_or("otlp.exporter"),
            Self::OtlpStartupWorker(source) => source.diagnostic_or("otlp.start_worker"),
            Self::OtlpShutdownWorker(source) => source.diagnostic_or("otlp.shutdown_worker"),
            Self::OtlpShutdown(source) => source.diagnostic_or("otlp.shutdown"),
            Self::CpuUsage(source) => source.diagnostic_or("cpu.read"),
            Self::CpuSamplerPoisoned => reason!("cpu.poisoned"),
            Self::ProfilingUnavailable(
                crate::cpu::CpuProfilingUnavailable::UnsupportedPlatform,
            ) => reason!("profile.unsupported_platform"),
            Self::ProfilingUnavailable(_) => reason!("profile.disabled"),
            Self::ProfilingBusy => reason!("profile.busy"),
            Self::ProfileStart(source) => source.diagnostic_or("profile.start"),
            Self::ProfileReport(source) => source.diagnostic_or("profile.report"),
            Self::ProfileWorker(source) => source.diagnostic_or("profile.worker"),
            Self::ProfileSvg(source) => source.diagnostic_or("profile.svg"),
            Self::ProfileFirefox(source) => source.diagnostic_or("profile.firefox"),
        })
    }
}

#[cfg(all(unix, feature = "cpu-profiling"))]
pub(crate) fn worker_reason(error: &tokio::task::JoinError) -> Reason {
    if error.is_cancelled() {
        reason!("task.cancelled")
    } else {
        reason!("task.panicked")
    }
}

pub type ObservabilityResult<T> = Result<T, ObservabilityError>;
