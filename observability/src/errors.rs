use thiserror::Error;

#[derive(Debug, Error)]
pub enum ObservabilityError {
    #[error("prometheus recorder installation failed: {0}")]
    RecorderInstall(String),
    #[error("json serialization error: {0}")]
    Serialization(String),
    #[error("cpu profiling is not enabled in this build (compile with `--features cpu-profiling`)")]
    ProfilingDisabled,
    #[error("another cpu profile capture is already in progress")]
    ProfilingBusy,
    #[error("cpu profiling failed: {0}")]
    ProfilingFailed(String),
}

pub type ObservabilityResult<T> = Result<T, ObservabilityError>;
