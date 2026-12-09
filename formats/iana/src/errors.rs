use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum IanaFormatError {
    #[error("unknown IANA top-level media type: {0}")]
    UnknownMediaTopLevelType(String),
    #[error("unknown IANA RTCP control packet type: {0}")]
    UnknownRtcpPacketType(u8),
}

pub type IanaFormatResult<T> = Result<T, IanaFormatError>;
