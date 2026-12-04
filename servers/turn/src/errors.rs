use std::net::SocketAddr;

use stun_formats::{
    attributes::rfc8489::ErrorCode, builder::MessageBuilder, header::TransactionId,
    methods::StunMethod,
};
use thiserror::Error;
use turn_formats::error_codes;

#[derive(Debug, Error)]
pub enum TurnSessionError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("unsupported protocol: {0:?}")]
    UnsupportedProtocol(iana_formats::protocol_numbers::Protocol),
    #[error("unknown protocol: {0}")]
    UnknownProtocol(u8),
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
    #[error("got a message that is not a request where a request is expected: {0}")]
    ExpectRequest(stun_formats::message::Message),
    #[error("got a message that is not an indication where an indication is expected: {0}")]
    ExpectIndication(stun_formats::message::Message),
    #[error("error while building Allocation: {0}")]
    BuildAllocationError(String),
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
    #[error("no even port available")]
    NoEvenPortAvaliable,
    #[error("failed to make reservation: {0}")]
    MakeReservationFailed(u16),
    #[error("invalid reservation token: {0}")]
    InvalidReservationToken(turn_formats::attributes::rfc8656::ReservationToken),
}

pub type TurnSessionResult<T> = Result<T, TurnSessionError>;

impl TurnSessionError {
    /// Converts protocol-level TURN errors into a STUN Error Response message.
    /// Non-protocol/internal errors are returned as `Err(self)`.
    pub fn into_error_response(
        self,
        method: StunMethod,
        tid: TransactionId,
    ) -> TurnSessionResult<stun_formats::message::Message> {
        let error_code = match self {
            Self::Io(_)
            | Self::ExpectRequest(_)
            | Self::ExpectIndication(_)
            | Self::BuildAllocationError(_)
            | Self::StunSessionError(_) => return Err(self),
            Self::StunFormatError(err) => ErrorCode::with_reason(
                stun_formats::error_codes::ERROR_CODE_BAD_REQUEST,
                err.to_string(),
            ),
            Self::TurnFormatError(err) => ErrorCode::with_reason(
                stun_formats::error_codes::ERROR_CODE_BAD_REQUEST,
                err.to_string(),
            ),
            Self::UnsupportedProtocol(protocol) => ErrorCode::with_reason(
                error_codes::UNSUPPORTED_TRANSPORT_PROTOCOL,
                format!("{} is not supported", protocol),
            ),
            Self::UnknownProtocol(number) => ErrorCode::with_reason(
                error_codes::UNSUPPORTED_TRANSPORT_PROTOCOL,
                format!("{} is not recognized as a protocol", number),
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
            Self::NoEvenPortAvaliable => {
                ErrorCode::with_reason(error_codes::INSUFFICIENT_CAPACITY, "no even port available")
            }
            Self::MakeReservationFailed(port) => ErrorCode::with_reason(
                error_codes::INSUFFICIENT_CAPACITY,
                format!("failed to make reservation with port: {}", port),
            ),
            Self::InvalidReservationToken(token) => ErrorCode::with_reason(
                error_codes::INSUFFICIENT_CAPACITY,
                format!("no reservation token found for: {}", token),
            ),
        };

        Ok(MessageBuilder::new()
            .method(method)
            .error()
            .transaction_id(tid)
            .attr(&error_code)?
            .build()?)
    }
}
