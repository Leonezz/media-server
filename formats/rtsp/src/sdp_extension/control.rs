use std::{fmt, str::FromStr};

use sdp_formats::attributes::{SDPTrivialAttribute, extension::SdpAttributeExtension};
use url::Url;

use crate::errors::RtspMessageError;

#[derive(Debug, Clone, Default)]
pub enum RtspSDPControl {
    Absolute(Url),
    Relative(String),
    #[default]
    Asterisk,
}

impl RtspSDPControl {
    pub fn new() -> Self {
        Default::default()
    }
}

impl SdpAttributeExtension for RtspSDPControl {
    fn attr_name() -> &'static str {
        "control"
    }
    fn value(&self) -> Option<String> {
        Some(self.url_to_str().to_string())
    }
    fn into_attr(self) -> sdp_formats::attributes::SDPAttribute {
        sdp_formats::attributes::SDPAttribute::Trivial(SDPTrivialAttribute {
            name: Self::attr_name().to_string(),
            value: self.into_value(),
        })
    }
    fn try_from_attr(
        attr: &sdp_formats::attributes::SDPAttribute,
    ) -> Result<Self, sdp_formats::errors::SDPError> {
        match attr {
            sdp_formats::attributes::SDPAttribute::Trivial(trivial) => trivial.try_into(),
            _ => Err(sdp_formats::errors::SDPError::UnexpectedAttribute(
                Self::attr_name(),
            )),
        }
    }
}

impl FromStr for RtspSDPControl {
    type Err = RtspMessageError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "*" => Ok(Self::Asterisk),
            s if s.contains("://") => Ok(Self::Absolute(s.parse()?)),
            s => Ok(Self::Relative(s.to_owned())),
        }
    }
}

impl RtspSDPControl {
    pub fn url_to_str(&self) -> &str {
        match self {
            Self::Absolute(url) => url.as_str(),
            Self::Relative(url) => url,
            Self::Asterisk => "*",
        }
    }
}

impl TryFrom<&SDPTrivialAttribute> for RtspSDPControl {
    type Error = sdp_formats::errors::SDPError;
    fn try_from(value: &SDPTrivialAttribute) -> Result<Self, Self::Error> {
        if value.name != Self::attr_name() {
            return Err(Self::Error::UnexpectedAttribute(Self::attr_name()));
        }
        let target = value
            .value
            .as_deref()
            .map(|v| v.trim_end_matches([' ', '\t']))
            .filter(|v| !v.is_empty())
            .ok_or(Self::Error::MissingAttributeValue(Self::attr_name()))?;
        target
            .parse()
            .map_err(|err| Self::Error::extension(Self::attr_name(), err))
    }
}

impl fmt::Display for RtspSDPControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.clone().into_attr().fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_target_excludes_trailing_line_padding() {
        for target in ["*", "trackID=1", "rtsp://example.com/live/trackID=1"] {
            let attr = format!("control:{target} \t").parse().unwrap();
            assert_eq!(
                RtspSDPControl::try_from_attr(&attr).unwrap().url_to_str(),
                target
            );
        }
        for attr in ["control", "control: \t"] {
            assert!(RtspSDPControl::try_from_attr(&attr.parse().unwrap()).is_err());
        }
    }
}
