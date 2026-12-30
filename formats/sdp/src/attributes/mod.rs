pub mod conf_type;
pub mod crypto;
pub mod extension;
pub mod fmtp;
pub mod media_direction;
pub mod orient;
pub mod rfc5576;
pub mod rtcp;
pub mod rtpmap;
use std::{fmt, str::FromStr};

use conf_type::ConferenceType;
use crypto::SdpCryptoAttribute;
use extension::SdpExtensionInspector;
use fmtp::FormatParameters;
use media_direction::MediaDirection;
use orient::Orient;
use rtpmap::RtpMap;
use wire_codec::{TextCursor, TextInspect, WireSchema};

use crate::{CRLF, errors::SDPError};

/// Parse an unsigned SDP field, preserving the parser location and the token's byte range in the root input.
#[track_caller]
pub fn parse_uint<'a, N>(
    c: &mut impl TextCursor<'a>,
    field: wire_codec::FieldSpec,
    token: &'a str,
    name: &'static str,
) -> Result<N, SDPError>
where
    N: FromStr<Err = std::num::ParseIntError> + Copy + Into<u64> + wire_codec::InspectLabel,
{
    let root = c.root_str();
    // The parser invokes the closure inside the cursor. Capture the field
    // reader's location before crossing that boundary.
    let origin = yams_diagnostics::SourceLocation::caller();
    c.parse_uint_str(field, token, |source| SDPError::InvalidInteger {
        field: name,
        source,
        range: wire_codec::subslice_byte_range(root.as_bytes(), token.as_bytes()),
        origin,
    })
}

/// 5.13. Attributes ("a=")
/// a=<attribute-name>
/// a=<attribute-name>:<attribute-value>
#[derive(Debug, Clone, WireSchema)]
#[wire(name = "sdp_attribute", spec = media_standards::RFC8866, syntax = "5.13")]
#[wire_scope(
    rtpmap,
    doc = "Structured RTP payload type mapping parsed from an rtpmap attribute value."
)]
#[wire_scope(
    fmtp,
    doc = "Structured format-specific parameters parsed from an fmtp attribute value."
)]
#[wire_scope(
    crypto,
    spec = media_standards::RFC4568,
    syntax = "9.1",
    doc = "Structured SDES security description parsed from a crypto attribute value."
)]
#[wire_transient(
    attr_value,
    domain = Contextual,
    doc = "Value interpreted according to the attribute name, such as a packet duration, orientation, or language tag."
)]
#[wire_transient(
    colon,
    domain = Fixed,
    doc = "Colon delimiter separating the attribute name from its value in value attributes."
)]
#[wire_transient(
    trailing_whitespace,
    domain = Reserved,
    doc = "Horizontal padding after a structured attribute value."
)]
pub struct SDPTrivialAttribute {
    /// Attribute token preceding any colon, identifying a property or value attribute at session or media level.
    #[wire(values = SDPAttribute)]
    pub name: String,
    /// Raw attribute value following the colon for unrecognized or extension attributes, absent for property attributes.
    #[wire(domain = Opaque)]
    pub value: Option<String>,
}

impl fmt::Display for SDPTrivialAttribute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "a={}", self.name)?;
        if let Some(value) = &self.value {
            write!(f, ":{}{}", value, CRLF)?;
        } else {
            write!(f, "{}", CRLF)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub enum SDPAttribute {
    Trivial(SDPTrivialAttribute),
    #[deprecated]
    Cat(String),
    #[deprecated]
    Keywds(String),
    Tool(String),
    PTime(f64),    // TODO: bound to none zero
    MaxPTime(f64), // TODO: bound to none zero
    RtpMap(RtpMap),
    MediaDirection(MediaDirection),
    Orient(Orient),
    Type(ConferenceType),
    Charset(String), // TODO: bound with current chaset list
    SDPLang(String), // TODO: bound with language list
    Lang(String),    // TODO: bound with language list
    Framerate(f64),  // TODO: bound to none zero
    Quality(u64),    // TODO: bound to none zero
    Fmtp(FormatParameters),
    Crypto(SdpCryptoAttribute),
}

// The attribute enum carries heterogeneous payloads. The code on the wire is
// the name before the colon, including for the direction-only attributes.
impl wire_codec::InspectValues for SDPAttribute {
    const TABLE: &'static wire_codec::ValueTable = {
        use wire_codec::{RefRole, ValueInfo, ValueKey, ValueStatus, ValueTable};

        macro_rules! attribute {
            ($name:literal, $summary:literal, $spec:ident, $clause:literal) => {
                attribute!($name, $summary, $spec, $clause, Assigned)
            };
            ($name:literal, $summary:literal, $spec:ident, $clause:literal, $status:ident) => {
                ValueInfo {
                    key: ValueKey::Text($name),
                    label: $name,
                    summary: Some($summary),
                    status: ValueStatus::$status,
                    refs: &[media_standards::$spec.reference(RefRole::ValueTable, Some($clause))],
                }
            };
        }

        static TABLE: ValueTable = ValueTable::new(
            "sdp.attribute",
            &[media_standards::RFC8866.reference(RefRole::ValueTable, Some("8.2.4"))],
            &[
                attribute!(
                    "cat",
                    "Obsolete session category.",
                    RFC8866,
                    "6.1",
                    Deprecated
                ),
                attribute!("charset", "Character set of session text.", RFC8866, "6.10"),
                attribute!("control", "RTSP control URI.", RFC7826, "D.1.1"),
                attribute!("crypto", "Media security description.", RFC4568, "9.1"),
                attribute!("fmtp", "Format-specific parameters.", RFC8866, "6.15"),
                attribute!("framerate", "Maximum frame rate.", RFC8866, "6.13"),
                attribute!(
                    "inactive",
                    "Neither send nor receive media.",
                    RFC8866,
                    "6.7"
                ),
                attribute!(
                    "keywds",
                    "Obsolete session keywords.",
                    RFC8866,
                    "6.2",
                    Deprecated
                ),
                attribute!("lang", "Language of the media.", RFC8866, "6.12"),
                attribute!(
                    "maxptime",
                    "Maximum media duration per packet.",
                    RFC8866,
                    "6.5"
                ),
                attribute!(
                    "mtag",
                    "RTSP session description version tag.",
                    RFC7826,
                    "D.1.9"
                ),
                attribute!("orient", "Orientation for display.", RFC8866, "6.8"),
                attribute!("ptime", "Media duration per packet.", RFC8866, "6.4"),
                attribute!("quality", "Suggested encoding quality.", RFC8866, "6.14"),
                attribute!("range", "RTSP presentation time range.", RFC7826, "D.1.6"),
                attribute!("recvonly", "Receive media only.", RFC8866, "6.7"),
                attribute!(
                    "rtcp-mux",
                    "Multiplex RTP and RTCP on one port.",
                    RFC5761,
                    "5.1.1"
                ),
                attribute!(
                    "rtcp-mux-only",
                    "Require exclusive RTP and RTCP multiplexing.",
                    RFC8858,
                    "3"
                ),
                attribute!("rtcp-rsize", "Allow reduced-size RTCP.", RFC5506, "5"),
                attribute!(
                    "rtpmap",
                    "Payload type to encoding mapping.",
                    RFC8866,
                    "6.6"
                ),
                attribute!("sdplang", "Language of the description.", RFC8866, "6.11"),
                attribute!("sendonly", "Send media only.", RFC8866, "6.7"),
                attribute!("sendrecv", "Send and receive media.", RFC8866, "6.7"),
                attribute!("ssrc", "Source-specific attribute.", RFC5576, "4.1"),
                attribute!("ssrc-group", "Group of related sources.", RFC5576, "4.2"),
                attribute!(
                    "tool",
                    "Application that created the session.",
                    RFC8866,
                    "6.3"
                ),
                attribute!("type", "Conference type.", RFC8866, "6.9"),
            ],
        );
        &TABLE
    };
}

impl SDPAttribute {
    pub fn name(&self) -> &str {
        match self {
            #[allow(deprecated)]
            Self::Cat(_) => "cat",
            #[allow(deprecated)]
            Self::Keywds(_) => "keywds",
            Self::Tool(_) => "tool",
            Self::PTime(_) => "ptime",
            Self::MaxPTime(_) => "maxptime",
            Self::RtpMap(_) => "rtpmap",
            Self::MediaDirection(d) => d.to_str(),
            Self::Orient(_) => "orient",
            Self::Type(_) => "type",
            Self::Charset(_) => "charset",
            Self::SDPLang(_) => "sdplang",
            Self::Lang(_) => "lang",
            Self::Framerate(_) => "framerate",
            Self::Quality(_) => "quality",
            Self::Fmtp(_) => "fmtp",
            Self::Crypto(_) => "crypto",
            Self::Trivial(trivial) => trivial.name.as_ref(),
        }
    }
}

impl SDPAttribute {
    pub(crate) fn decode_text_with<'a, C: TextCursor<'a>>(
        c: &mut C,
        ext: &dyn SdpExtensionInspector,
        lookup_codec: &dyn Fn(u8) -> Option<String>,
    ) -> Result<Self, SDPError> {
        let f = &SDPTrivialAttribute::F;
        let s = c.remaining_str();
        let (k, has_colon, v) = match s.split_once(':') {
            Some((k, v)) => (k, true, v),
            None => (s, false, &s[s.len()..]),
        };
        c.record_str(f.name, k);
        if has_colon {
            c.record_str(f.colon, &s[k.len()..k.len() + 1]);
            // RFC 8866 §§5.13, 9: byte-string is nonempty. SP and HTAB are
            // data, and a colon never introduces a property attribute.
            extension::required_token(c, f.value, Some(v), "attribute-value")?;
            if v.contains(['\0', '\r', '\n']) {
                c.try_map_redacted_str::<(), _>(f.value, v, |_| {
                    Err(SDPError::InvalidAttributeLine("attribute-value"))
                })?;
            }
        }
        let text_value = |c: &mut C| -> Result<String, SDPError> {
            let value = extension::required_token(c, f.attr_value, Some(v), "attribute-value")?;
            Ok(c.record_str(f.attr_value, value).to_owned())
        };
        // Keep byte-string values intact. Only structured attributes accept
        // trailing horizontal whitespace as padding outside their grammar.
        let mut trailing = "";
        let mut token = || {
            let value = v.trim_end_matches([' ', '\t']);
            trailing = &v[value.len()..];
            value
        };
        let attr = match k {
            #[allow(deprecated)]
            "cat" => Ok(Self::Cat(text_value(c)?)),
            #[allow(deprecated)]
            "keywds" => Ok(Self::Keywds(text_value(c)?)),
            "tool" => Ok(Self::Tool(text_value(c)?)),
            "ptime" => Ok(Self::PTime(c.parse_float_str::<f64, _, _>(
                f.attr_value,
                token(),
                |err| SDPError::decimal("ptime", err),
            )?)),
            "maxptime" => Ok(Self::MaxPTime(c.parse_float_str::<f64, _, _>(
                f.attr_value,
                token(),
                |err| SDPError::decimal("maxptime", err),
            )?)),
            "rtpmap" => Ok(Self::RtpMap(c.scope_str(
                f.rtpmap,
                token(),
                RtpMap::decode_text,
            )?)),
            "recvonly" | "sendrecv" | "sendonly" | "inactive" => {
                if has_colon {
                    c.try_map_str::<&str, _, _>(f.value, v, |_| {
                        Err(SDPError::SyntaxError("media direction takes no value"))
                    })?;
                }
                Ok(Self::MediaDirection(k.parse()?))
            }
            "orient" => Ok(Self::Orient(c.parse_from_str(
                f.attr_value,
                token(),
                |e| e,
            )?)),
            "type" => Ok(Self::Type(c.parse_from_str(
                f.attr_value,
                token(),
                |e| e,
            )?)),
            "charset" => Ok(Self::Charset(text_value(c)?)),
            "sdplang" => Ok(Self::SDPLang(text_value(c)?)),
            "lang" => Ok(Self::Lang(text_value(c)?)),
            "framerate" => Ok(Self::Framerate(c.parse_float_str::<f64, _, _>(
                f.attr_value,
                token(),
                |err| SDPError::decimal("framerate", err),
            )?)),
            "quality" => Ok(Self::Quality(c.parse_uint_str::<u64, _, _>(
                f.attr_value,
                token(),
                |err| SDPError::integer("quality", err),
            )?)),
            "fmtp" => {
                let fp = c.scope_str(f.fmtp, v, |fc| {
                    FormatParameters::decode_with(fc, |fmt, params, tc| {
                        let codec_name = lookup_codec(fmt);
                        ext.inspect_fmtp_params(fmt, codec_name.as_deref(), params, tc)
                    })
                })?;
                Ok(Self::Fmtp(fp))
            }
            "crypto" => Ok(Self::Crypto(c.scope_str(
                f.crypto,
                token(),
                SdpCryptoAttribute::decode_text,
            )?)),
            _ => {
                let opt_val = if has_colon {
                    let _ = c.record_str(f.value, v);
                    Some(v)
                } else {
                    None
                };
                c.inspect_with_tracer(|tc| {
                    ext.inspect_extension_attr(k, opt_val, tc);
                });
                Ok(Self::Trivial(SDPTrivialAttribute {
                    name: k.to_owned(),
                    value: opt_val.map(str::to_owned),
                }))
            }
        };
        if attr.is_ok() && !trailing.is_empty() {
            c.record_str(f.trailing_whitespace, trailing);
        }
        attr
    }
}

impl FromStr for SDPAttribute {
    type Err = SDPError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut reader = wire_codec::PlainTextReader::new(s);
        Self::decode_text_with(&mut reader, &extension::NoopSdpExtensionInspector, &|_| {
            None
        })
    }
}

impl fmt::Display for SDPAttribute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())?;
        match self {
            #[allow(deprecated)]
            Self::Cat(cat) => write!(f, ":{}", cat),
            #[allow(deprecated)]
            Self::Keywds(keywds) => write!(f, ":{}", keywds),
            Self::Tool(tool) => write!(f, ":{}", tool),
            Self::PTime(ptime) => write!(f, ":{}", ptime),
            Self::MaxPTime(max_ptime) => write!(f, ":{}", max_ptime),
            Self::RtpMap(rtpmap) => write!(f, ":{}", rtpmap),
            Self::MediaDirection(_) => Ok(()),
            Self::Orient(orient) => write!(f, ":{}", orient),
            Self::Type(tp) => write!(f, ":{}", tp),
            Self::Charset(cs) => write!(f, ":{}", cs),
            Self::SDPLang(lang) => write!(f, ":{}", lang),
            Self::Lang(lang) => write!(f, ":{}", lang),
            Self::Framerate(fr) => write!(f, ":{}", fr),
            Self::Quality(qu) => write!(f, ":{}", qu),
            Self::Fmtp(fmtp) => write!(f, ":{}", fmtp),
            Self::Crypto(crypto) => write!(f, ":{}", crypto),
            Self::Trivial(trivial) => {
                if let Some(value) = &trivial.value {
                    write!(f, ":{}", value)?;
                }
                Ok(())
            }
        }
    }
}
