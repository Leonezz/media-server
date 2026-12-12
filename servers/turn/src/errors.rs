use std::net::SocketAddr;

use stun_formats::{attributes::rfc8489::ErrorCode, builder::Signing, message::Message};
use thiserror::Error;
use turn_formats::error_codes;

#[derive(Debug, Error)]
pub enum TurnSessionError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("unsupported protocol: {0:?}")]
    UnsupportedProtocol(iana_formats::protocol_numbers::Protocol),
    #[error("unsupported address family: {0}")]
    UnsupportedAddressFamily(iana_formats::address_family::AddressFamily),
    #[error("peer address family not match: {0}")]
    PeerAddressFamilyNotMatch(iana_formats::address_family::AddressFamily),
    #[error("stun session error: {0}")]
    StunSessionError(#[from] stun_server::errors::STUNSessionError),
    #[error("stun format error: {0}")]
    StunFormatError(#[from] stun_formats::errors::StunMessageError),
    #[error("turn format error: {0}")]
    TurnFormatError(#[from] turn_formats::errors::TurnMessageError),
    #[error("expected a TURN request")]
    ExpectRequest,
    #[error("expected a TURN indication")]
    ExpectIndication,
    #[error("invalid Allocate request")]
    InvalidAllocate,
    #[error("allocation mismatch from: {remote} to {local}")]
    AllocationMismatch {
        remote: SocketAddr,
        local: SocketAddr,
    },
    #[error("channel not match: channel_number: {channel_number}, peer: {peer}")]
    ChannelNotMatch {
        channel_number: u16,
        peer: SocketAddr,
    },
    #[error("insufficient allocation capacity")]
    InsufficientCapacity,
}

pub type TurnSessionResult<T> = Result<T, TurnSessionError>;

impl TurnSessionError {
    /// Converts protocol-level TURN errors into a STUN Error Response message.
    /// Non-protocol/internal errors are returned as `Err(self)`.
    pub(crate) fn into_error_response(
        self,
        request: &Message,
        signing: Signing<'_>,
    ) -> TurnSessionResult<Message> {
        let error_code = match self {
            Self::Io(_)
            | Self::ExpectRequest
            | Self::ExpectIndication
            | Self::StunSessionError(_) => return Err(self),
            Self::StunFormatError(_) | Self::TurnFormatError(_) | Self::InvalidAllocate => {
                ErrorCode::new(stun_formats::error_codes::ERROR_CODE_BAD_REQUEST)
            }
            Self::UnsupportedProtocol(protocol) => ErrorCode::with_reason(
                error_codes::UNSUPPORTED_TRANSPORT_PROTOCOL,
                format!("{} is not supported", protocol),
            ),
            Self::UnsupportedAddressFamily(family) => ErrorCode::with_reason(
                error_codes::ADDRESS_FAMILY_NOT_SUPPORTED,
                format!("{} is not supported", family),
            ),
            Self::PeerAddressFamilyNotMatch(family) => ErrorCode::with_reason(
                error_codes::PEER_ADDRESS_FAMILY_MISMATCH,
                format!(
                    "address family {} not match the relayed transport address",
                    family
                ),
            ),
            Self::AllocationMismatch { remote, local } => ErrorCode::with_reason(
                error_codes::ALLOCATION_MISMATCH,
                format!("allocation from {} to {} mismatch", remote, local),
            ),
            Self::ChannelNotMatch { .. } => ErrorCode::with_reason(
                stun_formats::error_codes::ERROR_CODE_BAD_REQUEST,
                self.to_string(),
            ),
            Self::InsufficientCapacity => ErrorCode::with_reason(
                error_codes::INSUFFICIENT_CAPACITY,
                error_codes::default_reason_phrase(error_codes::INSUFFICIENT_CAPACITY),
            ),
        };
        Ok(Message::error_response(request)
            .attr(&error_code)?
            .finish(signing)?)
    }
}
