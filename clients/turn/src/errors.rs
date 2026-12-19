use std::io;

use thiserror::Error;

use turn_formats::errors::TurnMessageError;
use yams_diagnostics::{Diagnostic, Reason, find_source, reason, with_context};

/// Operation names are public. Transaction tags also contain private peer data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnOperation {
    Allocate,
    Refresh,
    Deallocate,
    CreatePermission,
    ChannelBind,
}

impl TurnOperation {
    pub fn label(self) -> &'static str {
        match self {
            Self::Allocate => "allocate",
            Self::Refresh => "refresh",
            Self::Deallocate => "deallocate",
            Self::CreatePermission => "create_permission",
            Self::ChannelBind => "channel_bind",
        }
    }
}

#[with_context]
#[derive(Debug, Error)]
pub enum TurnClientError {
    #[context(from = io::Error)]
    #[error("TURN transport I/O failed")]
    Io,
    #[context(from = TurnMessageError)]
    #[error("TURN encoding failed")]
    Encoding,
    #[context]
    #[error("invalid TURN response attribute")]
    Attribute,
    #[error("TURN {operation:?} response missing {attribute}")]
    MissingAttribute {
        operation: TurnOperation,
        attribute: &'static str,
    },
    #[error("TURN {operation:?} rejected with code {status}")]
    Rejected {
        operation: TurnOperation,
        status: u16,
    },
    #[error("TURN {operation:?} timed out")]
    Timeout { operation: TurnOperation },
    #[error("TURN session closed")]
    Closed,
}

impl Diagnostic for TurnClientError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Io(_) => return find_source::<io::Error>(self)?.diagnostic(),
            Self::Encoding(_) => return find_source::<TurnMessageError>(self)?.diagnostic(),
            Self::Attribute(_) => reason!("turn.invalid_attribute"),
            Self::MissingAttribute {
                operation,
                attribute,
            } => reason!(
                "turn.missing_attribute",
                method = operation.label(),
                attribute = *attribute
            ),
            Self::Rejected { operation, status } => reason!(
                "turn.rejected",
                method = operation.label(),
                status = *status
            ),
            Self::Timeout { operation } => reason!("turn.timeout", method = operation.label()),
            Self::Closed => reason!("turn.closed"),
        })
    }
}

pub type TurnClientResult<T> = Result<T, TurnClientError>;
