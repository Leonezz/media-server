use std::{fmt, str::FromStr};

use wire_codec::{ContextualField, FieldSpec, InspectLabel};

use crate::errors::RtspMessageError;

#[derive(Debug, Default, Clone, InspectLabel)]
#[inspect(table = "rtsp.version", spec = media_standards::RFC7826, clause = "4.1")]
pub enum RtspVersion {
    /// Real Time Streaming Protocol version 1.0.
    #[inspect(value = "RTSP/1.0", spec = media_standards::RFC2326, clause = "3.1")]
    V1,
    /// Real-Time Streaming Protocol version 2.0.
    #[default]
    #[inspect(value = "RTSP/2.0")]
    V2,
    #[inspect(none)]
    Other(String),
}

impl RtspVersion {
    /// Versioned fields declare the 2.0 table first and the 1.0 table second.
    /// A future version cannot inherit either assignment without evidence.
    pub(crate) fn select(&self, field: ContextualField<2>) -> FieldSpec {
        match self {
            Self::V2 => field.when(true),
            Self::V1 => field.when(false),
            Self::Other(_) => field.unresolved(),
        }
    }

    pub(crate) fn validate(&self) -> Result<(), RtspMessageError> {
        if let Self::Other(value) = self {
            value.parse::<Self>()?;
        }
        Ok(())
    }
}

impl FromStr for RtspVersion {
    type Err = RtspMessageError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "RTSP/1.0" => Ok(Self::V1),
            "RTSP/2.0" => Ok(Self::V2),
            value if value.starts_with("RTSP/1.") || value.starts_with("RTSP/2.") => {
                if value.strip_prefix("RTSP/").unwrap().parse::<f64>().is_err() {
                    return Err(RtspMessageError::UnknownRtspVersion);
                }
                Ok(Self::Other(value.to_owned()))
            }
            _ => Err(RtspMessageError::UnknownRtspVersion),
        }
    }
}

impl<'a> From<&'a RtspVersion> for &'a str {
    fn from(value: &'a RtspVersion) -> Self {
        match value {
            RtspVersion::V1 => "RTSP/1.0",
            RtspVersion::V2 => "RTSP/2.0",
            RtspVersion::Other(v) => v.as_str(),
        }
    }
}

impl fmt::Display for RtspVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let str: &str = self.into();
        f.write_str(str)
    }
}
