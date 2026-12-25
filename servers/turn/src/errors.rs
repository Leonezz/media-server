use std::net::SocketAddr;

use stun_formats::{attributes::rfc8489::ErrorCode, builder::Signing, message::Message};
use thiserror::Error;
use turn_formats::error_codes;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum TurnSessionError {
    #[context(from = std::io::Error, diagnostic)]
    #[error("TURN transport I/O failed")]
    Io,
    #[context]
    #[error("could not bind TURN relay")]
    BindRelay,
    #[context]
    #[error("TURN transport read failed")]
    Read,
    #[context]
    #[error("TURN transport deadline exceeded")]
    Timeout,
    #[context]
    #[error("TURN transport framing failed")]
    Framing,
    #[context]
    #[error("TURN allocation command channel closed")]
    CommandClosed,
    #[context]
    #[error("TURN allocation did not reply")]
    ReplyLost,
    #[context]
    #[error("TURN allocation task exited unexpectedly")]
    Worker,
    #[error("unsupported protocol: {0:?}")]
    UnsupportedProtocol(iana_formats::protocol_numbers::Protocol),
    #[error("unsupported address family: {0}")]
    UnsupportedAddressFamily(iana_formats::address_family::AddressFamily),
    #[error("peer address family not match: {0}")]
    PeerAddressFamilyNotMatch(iana_formats::address_family::AddressFamily),
    #[error("TURN authentication failed")]
    Authentication(#[from] stun_server::errors::StunAuthFailure),
    #[error("stun session error: {0}")]
    StunSessionError(#[from] stun_server::errors::STUNSessionError),
    #[context(from = server_utils::tls::ServerTlsError, diagnostic)]
    #[error("invalid TURN DTLS configuration")]
    Dtls,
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
    #[error("TURN request forbidden")]
    Forbidden,
    #[error("TURN peer connection already exists")]
    ConnectionAlreadyExists,
    #[error("TURN peer TCP connection timed out or failed")]
    ConnectionTimeoutOrFailure,
    #[error("TURN credentials do not match allocation")]
    WrongCredentials,
}

pub type TurnSessionResult<T> = Result<T, TurnSessionError>;

impl Diagnostic for TurnSessionError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Io(e) | Self::BindRelay(e) => return e.diagnostic(),
            Self::Read(_) => reason!("turn.read"),
            Self::Timeout(_) => reason!("turn.timeout"),
            Self::Framing(_) => reason!("turn.framing"),
            Self::CommandClosed(_) => reason!("turn.command_closed"),
            Self::ReplyLost(_) => reason!("turn.reply_lost"),
            Self::Worker(_) => reason!("turn.worker"),
            Self::Authentication(error) => return error.diagnostic(),
            Self::StunSessionError(error) => return error.diagnostic(),
            Self::Dtls(error) => return error.diagnostic(),
            Self::StunFormatError(error) => return error.diagnostic(),
            Self::TurnFormatError(error) => return error.diagnostic(),
            Self::UnsupportedProtocol(_) => reason!("turn.unsupported_protocol"),
            Self::UnsupportedAddressFamily(family) => {
                reason!("turn.unsupported_family", family = family.inner())
            }
            Self::PeerAddressFamilyNotMatch(family) => {
                reason!("turn.peer_family", family = family.inner())
            }
            Self::ExpectRequest => reason!("turn.expected_request"),
            Self::ExpectIndication => reason!("turn.expected_indication"),
            Self::InvalidAllocate => reason!("turn.invalid_allocate"),
            Self::AllocationMismatch { .. } => reason!("turn.allocation_mismatch"),
            Self::ChannelNotMatch { channel_number, .. } => {
                reason!("turn.channel_mismatch", channel = *channel_number)
            }
            Self::InsufficientCapacity => reason!("turn.capacity"),
            Self::Forbidden => reason!("turn.forbidden"),
            Self::ConnectionAlreadyExists => reason!("turn.connection_exists"),
            Self::ConnectionTimeoutOrFailure => reason!("turn.connection_failed"),
            Self::WrongCredentials => reason!("turn.wrong_credentials"),
        })
    }
}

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
            | Self::Read(_)
            | Self::Timeout(_)
            | Self::Framing(_)
            | Self::CommandClosed(_)
            | Self::ReplyLost(_)
            | Self::Worker(_)
            | Self::ExpectRequest
            | Self::ExpectIndication
            | Self::Authentication(_)
            | Self::StunSessionError(_)
            | Self::Dtls(_) => return Err(self),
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
            Self::InsufficientCapacity | Self::BindRelay(_) => ErrorCode::with_reason(
                error_codes::INSUFFICIENT_CAPACITY,
                error_codes::default_reason_phrase(error_codes::INSUFFICIENT_CAPACITY),
            ),
            Self::Forbidden => ErrorCode::with_reason(
                error_codes::FORBIDDEN,
                error_codes::default_reason_phrase(error_codes::FORBIDDEN),
            ),
            Self::ConnectionAlreadyExists => ErrorCode::with_reason(
                error_codes::CONNECTION_ALREADY_EXISTS,
                error_codes::default_reason_phrase(error_codes::CONNECTION_ALREADY_EXISTS),
            ),
            Self::ConnectionTimeoutOrFailure => ErrorCode::with_reason(
                error_codes::CONNECTION_TIMEOUT_OR_FAILURE,
                error_codes::default_reason_phrase(error_codes::CONNECTION_TIMEOUT_OR_FAILURE),
            ),
            Self::WrongCredentials => ErrorCode::with_reason(
                error_codes::WRONG_CREDENTIALS,
                error_codes::default_reason_phrase(error_codes::WRONG_CREDENTIALS),
            ),
        };
        Ok(Message::error_response(request)
            .attr(&error_code)?
            .finish(signing)?)
    }
}
