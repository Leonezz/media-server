//! RFC 8445 / RFC 8839: ICE SDP Attributes (`a=ice-lite`, `a=ice-ufrag`, `a=ice-pwd`, `a=ice-options`, `a=candidate`).

use std::{fmt, net::IpAddr, str::FromStr};

use sdp_formats::{
    attributes::{SDPAttribute, SDPTrivialAttribute, extension::SdpAttributeExtension},
    errors::SDPError,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IceLite;

impl SdpAttributeExtension for IceLite {
    fn attr_name() -> &'static str {
        "ice-lite"
    }

    fn value(&self) -> Option<String> {
        None
    }

    fn into_attr(self) -> SDPAttribute {
        SDPAttribute::Trivial(SDPTrivialAttribute {
            name: Self::attr_name().to_owned(),
            value: None,
        })
    }

    fn try_from_attr(attr: &SDPAttribute) -> Result<Self, SDPError> {
        match attr {
            SDPAttribute::Trivial(t) if t.name == Self::attr_name() => Ok(Self),
            _ => Err(SDPError::InvalidAttributeExtension(format!(
                "{} not match {} extension",
                attr,
                Self::attr_name()
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IceUfrag(pub String);

impl SdpAttributeExtension for IceUfrag {
    fn attr_name() -> &'static str {
        "ice-ufrag"
    }

    fn value(&self) -> Option<String> {
        Some(self.0.clone())
    }

    fn into_attr(self) -> SDPAttribute {
        SDPAttribute::Trivial(SDPTrivialAttribute {
            name: Self::attr_name().to_owned(),
            value: Some(self.0),
        })
    }

    fn try_from_attr(attr: &SDPAttribute) -> Result<Self, SDPError> {
        match attr {
            SDPAttribute::Trivial(t) if t.name == Self::attr_name() => {
                let raw = t.value.as_deref().ok_or_else(|| {
                    SDPError::InvalidAttributeExtension("missing value for ice-ufrag".to_owned())
                })?;
                Ok(Self(raw.trim().to_owned()))
            }
            _ => Err(SDPError::InvalidAttributeExtension(format!(
                "{} not match {} extension",
                attr,
                Self::attr_name()
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IcePwd(pub String);

impl SdpAttributeExtension for IcePwd {
    fn attr_name() -> &'static str {
        "ice-pwd"
    }

    fn value(&self) -> Option<String> {
        Some(self.0.clone())
    }

    fn into_attr(self) -> SDPAttribute {
        SDPAttribute::Trivial(SDPTrivialAttribute {
            name: Self::attr_name().to_owned(),
            value: Some(self.0),
        })
    }

    fn try_from_attr(attr: &SDPAttribute) -> Result<Self, SDPError> {
        match attr {
            SDPAttribute::Trivial(t) if t.name == Self::attr_name() => {
                let raw = t.value.as_deref().ok_or_else(|| {
                    SDPError::InvalidAttributeExtension("missing value for ice-pwd".to_owned())
                })?;
                Ok(Self(raw.trim().to_owned()))
            }
            _ => Err(SDPError::InvalidAttributeExtension(format!(
                "{} not match {} extension",
                attr,
                Self::attr_name()
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IceOptions(pub Vec<String>);

impl SdpAttributeExtension for IceOptions {
    fn attr_name() -> &'static str {
        "ice-options"
    }

    fn value(&self) -> Option<String> {
        Some(self.0.join(" "))
    }

    fn into_attr(self) -> SDPAttribute {
        SDPAttribute::Trivial(SDPTrivialAttribute {
            name: Self::attr_name().to_owned(),
            value: self.into_value(),
        })
    }

    fn try_from_attr(attr: &SDPAttribute) -> Result<Self, SDPError> {
        match attr {
            SDPAttribute::Trivial(t) if t.name == Self::attr_name() => {
                let raw = t.value.as_deref().ok_or_else(|| {
                    SDPError::InvalidAttributeExtension("missing value for ice-options".to_owned())
                })?;
                Ok(Self(raw.split_whitespace().map(|s| s.to_owned()).collect()))
            }
            _ => Err(SDPError::InvalidAttributeExtension(format!(
                "{} not match {} extension",
                attr,
                Self::attr_name()
            ))),
        }
    }
}

/// RFC 8839 §5.1 ICE Candidate (`a=candidate:<foundation> <component> <transport> <priority> <addr> <port> typ <type> ...`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub foundation: String,
    pub component: u16,
    pub transport: String,
    pub priority: u32,
    pub connection_address: String,
    pub port: u16,
    pub candidate_type: String,
    pub extensions: Vec<(String, String)>,
}

impl Candidate {
    /// Construct a UDP host candidate for ICE-Lite server announcements.
    pub fn udp_host(foundation: impl Into<String>, ip: IpAddr, port: u16) -> Self {
        Self {
            foundation: foundation.into(),
            component: 1,
            transport: "udp".to_owned(),
            priority: 2_130_706_431,
            connection_address: ip.to_string(),
            port,
            candidate_type: "host".to_owned(),
            extensions: Vec::new(),
        }
    }
}

impl SdpAttributeExtension for Candidate {
    fn attr_name() -> &'static str {
        "candidate"
    }

    fn value(&self) -> Option<String> {
        let mut s = format!(
            "{} {} {} {} {} {} typ {}",
            self.foundation,
            self.component,
            self.transport,
            self.priority,
            self.connection_address,
            self.port,
            self.candidate_type
        );
        for (k, v) in &self.extensions {
            s.push(' ');
            s.push_str(k);
            s.push(' ');
            s.push_str(v);
        }
        Some(s)
    }

    fn into_attr(self) -> SDPAttribute {
        SDPAttribute::Trivial(SDPTrivialAttribute {
            name: Self::attr_name().to_owned(),
            value: self.into_value(),
        })
    }

    fn try_from_attr(attr: &SDPAttribute) -> Result<Self, SDPError> {
        match attr {
            SDPAttribute::Trivial(t) if t.name == Self::attr_name() => {
                let raw = t.value.as_deref().ok_or_else(|| {
                    SDPError::InvalidAttributeExtension("missing value for candidate".to_owned())
                })?;
                raw.parse().map_err(SDPError::InvalidAttributeExtension)
            }
            _ => Err(SDPError::InvalidAttributeExtension(format!(
                "{} not match {} extension",
                attr,
                Self::attr_name()
            ))),
        }
    }
}

impl FromStr for Candidate {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let tokens: Vec<&str> = s.split_whitespace().collect();
        if tokens.len() < 8 || tokens[6] != "typ" {
            return Err(format!("invalid ice candidate: {}", s));
        }
        let foundation = tokens[0].to_owned();
        let component: u16 = tokens[1]
            .parse()
            .map_err(|e| format!("invalid candidate component: {}", e))?;
        let transport = tokens[2].to_owned();
        let priority: u32 = tokens[3]
            .parse()
            .map_err(|e| format!("invalid candidate priority: {}", e))?;
        let connection_address = tokens[4].to_owned();
        let port: u16 = tokens[5]
            .parse()
            .map_err(|e| format!("invalid candidate port: {}", e))?;
        let candidate_type = tokens[7].to_owned();

        let mut extensions = Vec::new();
        let mut idx = 8;
        while idx + 1 < tokens.len() {
            extensions.push((tokens[idx].to_owned(), tokens[idx + 1].to_owned()));
            idx += 2;
        }

        Ok(Self {
            foundation,
            component,
            transport,
            priority,
            connection_address,
            port,
            candidate_type,
            extensions,
        })
    }
}

impl fmt::Display for Candidate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.clone().into_attr().fmt(f)
    }
}
