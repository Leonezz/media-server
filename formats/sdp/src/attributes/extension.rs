use wire_codec::{FieldSpec, InspectTextReader, TextCursor};

use crate::{attributes::SDPAttribute, errors::SDPError};

/// Read a required value from a typed SDP extension attribute.
pub fn attribute_value<'a>(
    attr: &'a SDPAttribute,
    name: &'static str,
) -> Result<&'a str, SDPError> {
    match attr {
        SDPAttribute::Trivial(t) if t.name == name => t
            .value
            .as_deref()
            .ok_or(SDPError::MissingAttributeValue(name)),
        _ => Err(SDPError::UnexpectedAttribute(name)),
    }
}

/// A missing token has a zero-width span at the end of this attribute, even
/// when the cursor is nested in a larger SDP document.
pub fn required_token<'a>(
    cursor: &mut impl TextCursor<'a>,
    field: FieldSpec,
    token: Option<&'a str>,
    name: &'static str,
) -> Result<&'a str, SDPError> {
    if let Some(token) = token
        && !token.is_empty()
    {
        return Ok(token);
    }
    let input = cursor.remaining_str();
    cursor.try_map_str(field, &input[input.len()..], |_| {
        Err(SDPError::MissingAttributeValue(name))
    })
}

pub trait SdpAttributeExtension: Sized {
    fn attr_name() -> &'static str;
    fn value(&self) -> Option<String>;
    fn match_attribute(attr: &SDPAttribute) -> bool {
        attr.name() == Self::attr_name()
    }
    fn try_from_attr(attr: &SDPAttribute) -> Result<Self, SDPError>;
    fn into_attr(self) -> SDPAttribute;
    fn into_value(self) -> Option<String> {
        self.value()
    }
}

/// Decoupled tracing hook allowing upper-layer crates (`webrtc-formats`, `rtp-formats`, `analyzer`)
/// to expand `a=<name>:<value>` extension attributes and `a=fmtp:<fmt> <params>` codec parameters
/// into child [`wire_codec::SyntaxNode`]s / Base64 binary attachments without coupling `sdp-formats`.
pub trait SdpExtensionInspector {
    fn inspect_extension_attr<'a>(
        &self,
        _name: &'a str,
        _value: Option<&'a str>,
        _c: &mut InspectTextReader<'a>,
    ) {
    }

    /// Return true when the inspector owns the parameter span, including on
    /// a diagnosed failure. Otherwise the parent records one opaque field.
    fn inspect_fmtp_params<'a>(
        &self,
        _fmt: u8,
        _encoding_name: Option<&str>,
        _params: &'a str,
        _c: &mut InspectTextReader<'a>,
    ) -> bool {
        false
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct NoopSdpExtensionInspector;

impl SdpExtensionInspector for NoopSdpExtensionInspector {}
