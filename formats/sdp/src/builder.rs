use std::net::IpAddr;

use crate::{
    attributes::{
        SDPAttribute, SDPTrivialAttribute, extension::SdpAttributeExtension,
        fmtp::FormatParameters, rtpmap::RtpMap,
    },
    errors::{SDPError, SDPResult},
    session::{
        SDPAddrType, SDPAttrManager, SDPBandWidthInformation, SDPConnectionInformation, SDPEmail,
        SDPEncryptionKeys, SDPMediaDescription, SDPMediaLine, SDPMediaProtocol, SDPMediaType,
        SDPOrigin, SDPPhoneNumber, SDPRangedPort, SDPSessionInformation, SDPSessionName,
        SDPTimeInformation, SDPUri, Sdp,
    },
};

#[derive(Debug)]
pub struct SdpBuilder {
    session_description: Sdp,
}

impl SdpBuilder {
    pub fn new(origin: SDPOrigin, session_name: SDPSessionName, time: SDPTimeInformation) -> Self {
        Self {
            session_description: Sdp {
                version: 0,
                origin,
                session_name,
                time_information: vec![time],
                ..Sdp::default()
            },
        }
    }

    pub fn session_info(mut self, session_info: SDPSessionInformation) -> Self {
        self.session_description.session_information = Some(session_info);
        self
    }

    pub fn uri(mut self, uri: SDPUri) -> Self {
        self.session_description.uri = Some(uri);
        self
    }

    pub fn email(mut self, email: SDPEmail) -> Self {
        self.session_description.email_address.push(email);
        self
    }

    pub fn phone(mut self, phone: SDPPhoneNumber) -> Self {
        self.session_description.phone_number.push(phone);
        self
    }

    pub fn connection_info(mut self, connection: SDPConnectionInformation) -> Self {
        self.session_description.connection_information = Some(connection);
        self
    }

    pub fn bandwidth_info(
        mut self,
        bw_type: crate::session::SDPBandwidthType,
        bandwidth: u64,
    ) -> Self {
        self.session_description
            .bandwidth_information
            .push(SDPBandWidthInformation { bw_type, bandwidth });
        self
    }

    pub fn time_info(mut self, time: SDPTimeInformation) -> Self {
        self.session_description.time_information.push(time);
        self
    }

    pub fn encryption_keys(mut self, method: String, key: Option<String>) -> Self {
        self.session_description.encryption_keys = Some(SDPEncryptionKeys { method, key });
        self
    }

    pub fn trivial_attribute(self, name: String, value: Option<String>) -> Self {
        self.attribute(SDPAttribute::Trivial(SDPTrivialAttribute { name, value }))
    }

    pub fn attribute(mut self, attr: SDPAttribute) -> Self {
        self.session_description.attributes.push(attr);
        self
    }

    pub fn attribute_extension<T: SdpAttributeExtension>(mut self, attr_ext: T) -> Self {
        self.session_description.set_extension_attr(attr_ext);
        self
    }

    pub fn media_description(mut self, media: SdpMediaBuilder) -> Self {
        self.session_description.media_description.push(media.media);
        self
    }

    pub fn build(self) -> SDPResult<Sdp> {
        let sdp = self.session_description;
        let origin = &sdp.origin;
        token("origin username", &origin.user_name)?;
        token("origin network type", &origin.net_type.to_string())?;
        token("origin address type", &origin.addr_type.to_string())?;
        token("origin address", &origin.unicast_address)?;
        if sdp.session_name != " " {
            text("session name", &sdp.session_name)?;
        }
        for value in sdp.email_address.iter().chain(&sdp.phone_number) {
            text("contact", value)?;
        }
        validate_fields(
            sdp.session_information.as_deref(),
            sdp.connection_information.as_slice(),
            &sdp.bandwidth_information,
            sdp.encryption_keys.as_ref(),
            &sdp.attributes,
        )?;
        for media in &sdp.media_description {
            let line = &media.media_line;
            token("media type", &line.media_type.to_string())?;
            token("media protocol", &line.protocol.to_string())?;
            for format in &line.format {
                token("media format", format)?;
            }
            if line.port.range == Some(0) {
                return Err(SDPError::SyntaxError("empty media port range".into()));
            }
            // RFC 8866 §5.7: a session-level c= can cover any number of media.
            if sdp.connection_information.is_none() && media.connection_information.is_empty() {
                return Err(SDPError::SyntaxError(
                    "media has no connection information".into(),
                ));
            }
            validate_fields(
                media.media_title.as_deref(),
                &media.connection_information,
                &media.bandwidth,
                media.encryption_key.as_ref(),
                &media.attributes,
            )?;
        }
        Ok(sdp)
    }
}

/// Only the enclosing session can finalize a media section: its connection
/// information may be inherited from the session.
#[derive(Debug)]
pub struct SdpMediaBuilder {
    media: SDPMediaDescription,
}

impl SdpMediaBuilder {
    pub fn new(
        media_type: SDPMediaType,
        port: SDPRangedPort,
        protocol: SDPMediaProtocol,
        first_format: String,
    ) -> Self {
        Self {
            media: SDPMediaDescription {
                media_line: SDPMediaLine {
                    media_type,
                    port,
                    protocol,
                    format: vec![first_format],
                },
                ..SDPMediaDescription::default()
            },
        }
    }

    pub fn media_format(mut self, format: String) -> Self {
        self.media.media_line.format.push(format);
        self
    }

    pub fn title(mut self, title: SDPSessionInformation) -> Self {
        self.media.media_title = Some(title);
        self
    }

    pub fn connection(mut self, conn: SDPConnectionInformation) -> Self {
        self.media.connection_information.push(conn);
        self
    }

    pub fn bandwidth(mut self, bandwidth: SDPBandWidthInformation) -> Self {
        self.media.bandwidth.push(bandwidth);
        self
    }

    pub fn encryption_key(mut self, key: SDPEncryptionKeys) -> Self {
        self.media.encryption_key = Some(key);
        self
    }

    pub fn attribute(mut self, attr: SDPAttribute) -> Self {
        self.media.attributes.push(attr);
        self
    }

    pub fn trivial_attribute(self, name: String, value: Option<String>) -> Self {
        self.attribute(SDPAttribute::Trivial(SDPTrivialAttribute { name, value }))
    }

    pub fn attribute_extension<T: SdpAttributeExtension>(mut self, attr_ext: T) -> Self {
        self.media.set_extension_attr(attr_ext);
        self
    }

    pub fn rtpmap(self, rtpmap: RtpMap) -> Self {
        self.attribute(SDPAttribute::RtpMap(rtpmap))
    }

    pub fn fmtp(self, fmtp: FormatParameters) -> Self {
        self.attribute(SDPAttribute::Fmtp(fmtp))
    }
}

fn text(field: &str, value: &str) -> SDPResult<()> {
    if value.trim().is_empty() || value.contains(['\r', '\n', '\0']) {
        return Err(SDPError::SyntaxError(format!("invalid {field}")));
    }
    Ok(())
}

fn token(field: &str, value: &str) -> SDPResult<()> {
    text(field, value)?;
    if value.contains(char::is_whitespace) {
        return Err(SDPError::SyntaxError(format!("whitespace in {field}")));
    }
    Ok(())
}

fn validate_fields(
    title: Option<&str>,
    connections: &[SDPConnectionInformation],
    bandwidth: &[SDPBandWidthInformation],
    key: Option<&SDPEncryptionKeys>,
    attributes: &[SDPAttribute],
) -> SDPResult<()> {
    if let Some(title) = title {
        text("description", title)?;
    }
    for connection in connections {
        token("connection network type", &connection.net_type.to_string())?;
        token("connection address type", &connection.addr_type.to_string())?;
        let addr = &connection.connection_address;
        token("connection address", &addr.address)?;
        let valid = match addr.address.parse::<IpAddr>() {
            Ok(IpAddr::V4(_)) => {
                !matches!(connection.addr_type, SDPAddrType::IP6)
                    && addr.ttl.is_none_or(|n| u8::try_from(n).is_ok())
                    && (addr.range.is_none() || addr.ttl.is_some())
            }
            Ok(IpAddr::V6(_)) => {
                !matches!(connection.addr_type, SDPAddrType::IP4) && addr.ttl.is_none()
            }
            Err(_) => !addr.address.contains('/') && addr.ttl.is_none() && addr.range.is_none(),
        };
        if !valid || addr.range == Some(0) {
            return Err(SDPError::SyntaxError(
                "invalid connection address or range".into(),
            ));
        }
    }
    for entry in bandwidth {
        let kind = entry.bw_type.to_string();
        token("bandwidth type", &kind)?;
        if kind.contains(':') {
            return Err(SDPError::SyntaxError("invalid bandwidth type".into()));
        }
    }
    if let Some(key) = key {
        token("key method", &key.method)?;
        if let Some(value) = &key.key {
            text("key", value)?;
        }
        if key.method.contains(':') || key.key.as_deref().is_some_and(|value| value.contains(':')) {
            return Err(SDPError::SyntaxError("invalid key delimiter".into()));
        }
    }
    for attr in attributes {
        token("attribute name", attr.name())?;
        if attr.name().contains(':') {
            return Err(SDPError::SyntaxError("invalid attribute name".into()));
        }
        let line = attr.to_string();
        text("attribute", &line)?;
        // Extension attributes may use names with built-in syntax, e.g. fmtp.
        // Validate those through the same grammar as the reader.
        if matches!(
            attr,
            SDPAttribute::Trivial(_) | SDPAttribute::RtpMap(_) | SDPAttribute::Fmtp(_)
        ) {
            line.trim_end().parse::<SDPAttribute>()?;
        }
    }
    Ok(())
}
