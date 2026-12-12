use thiserror::Error;

#[derive(Debug, Error)]
pub enum AppError {
    #[error("invalid {field} ({origin}): {reason}")]
    InvalidConfig {
        field: String,
        origin: &'static str,
        reason: &'static str,
    },
    #[error("{name} failed: {source}")]
    Service {
        name: &'static str,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("{0} exited unexpectedly")]
    UnexpectedExit(&'static str),
    #[error("service task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
    #[error("shutdown signal failed: {0}")]
    Signal(std::io::Error),
    #[error("timed out shutting down services")]
    ShutdownTimeout,
}

impl AppError {
    pub(crate) fn service<E: std::error::Error + Send + Sync + 'static>(
        name: &'static str,
    ) -> impl FnOnce(E) -> Self {
        move |source| Self::Service {
            name,
            source: Box::new(source),
        }
    }
}

pub type AppResult<T> = Result<T, AppError>;
