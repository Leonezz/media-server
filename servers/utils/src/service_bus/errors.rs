use thiserror::Error;

#[derive(Debug, Error)]
pub enum ServiceBusError {
    #[error("service not registered for request type: {0}")]
    ServiceNotFound(&'static str),
    #[error("service already registered for request type: {0}")]
    DuplicateService(&'static str),
    #[error("service channel closed for request type: {0}")]
    ChannelClosed(&'static str),
    #[error("service handler dropped responder without replying for request type: {0}")]
    ResponseDropped(&'static str),
}

pub type ServiceBusResult<T> = Result<T, ServiceBusError>;
