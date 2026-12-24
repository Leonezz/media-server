use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason};

#[derive(Debug, thiserror::Error)]
pub enum ProResError {
    #[cfg(feature = "decode")]
    #[error("ProRes decode cancelled")]
    Cancelled,
    #[cfg(feature = "decode")]
    #[error("invalid ProRes component at byte {offset}: {source}")]
    Partition {
        offset: usize,
        #[source]
        source: Box<ProResError>,
    },
    #[error("ProRes input error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("invalid ProRes {field} value {value}")]
    Invalid { field: &'static str, value: u64 },
    #[error("unsupported ProRes bitstream version {0}")]
    Version(u8),
    #[error("ProRes {resource} requires {actual}, limit {limit}")]
    Limit {
        resource: &'static str,
        actual: usize,
        limit: usize,
    },
}

impl Diagnostic for ProResError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            #[cfg(feature = "decode")]
            Self::Cancelled => reason!("prores.cancelled"),
            #[cfg(feature = "decode")]
            Self::Partition { offset, .. } => reason!("prores.partition", offset),
            Self::Wire(ref err) => return err.diagnostic(),
            Self::Invalid { field, value } => reason!("prores.invalid", field, value),
            Self::Version(version) => reason!("prores.version", version),
            Self::Limit {
                resource,
                actual,
                limit,
            } => reason!("prores.limit", resource, actual, limit),
        })
    }
}

pub(crate) fn invalid(field: &'static str, value: impl Into<u64>) -> ProResError {
    ProResError::Invalid {
        field,
        value: value.into(),
    }
}

pub(crate) fn bounded(
    resource: &'static str,
    actual: usize,
    limit: usize,
) -> Result<(), ProResError> {
    if actual > limit {
        return Err(ProResError::Limit {
            resource,
            actual,
            limit,
        });
    }
    Ok(())
}
