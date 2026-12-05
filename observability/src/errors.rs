use thiserror::Error;

#[derive(Debug, Error)]
pub enum ObservabilityError {
    #[error("prometheus recorder installation failed: {0}")]
    RecorderInstall(String),
    #[error("json serialization error: {0}")]
    Serialization(String),
}

pub type ObservabilityResult<T> = Result<T, ObservabilityError>;
