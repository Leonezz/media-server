pub mod conf_type;
pub mod extension;
pub mod fmtp;
pub mod media_direction;
pub mod orient;
pub mod rtpmap;
use std::{fmt, str::FromStr};

use conf_type::ConferenceType;
use extension::SdpExtensionInspector;
use fmtp::FormatParameters;
use media_direction::MediaDirection;
use orient::Orient;
use rtpmap::RtpMap;
use wire_codec::{TextCursor, TextInspect, WireSchema};

use crate::{CRLF, errors::SDPError};

/// 5.13. Attributes ("a=")
/// a=<attribute-name>
/// a=<attribute-name>:<attribute-value>
#[derive(Debug, Clone, WireSchema)]
#[wire(name = "sdp_attribute")]
#[wire_scope(rtpmap)]
#[wire_scope(fmtp)]
#[wire_transient(attr_value)]
pub struct SDPTrivialAttribute {
    pub name: String,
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
            None => (s, false, ""),
        };
        let _ = c.record_str(f.name, k);
        match k {
            #[allow(deprecated)]
            "cat" => Ok(Self::Cat(c.record_str(f.attr_value, v).to_owned())),
            #[allow(deprecated)]
            "keywds" => Ok(Self::Keywds(c.record_str(f.attr_value, v).to_owned())),
            "tool" => Ok(Self::Tool(c.record_str(f.attr_value, v).to_owned())),
            "ptime" => Ok(Self::PTime(c.parse_float_str::<f64, _, _>(
                f.attr_value,
                v,
                |err| SDPError::InvalidAttributeLine(format!("parse ptime failed: {}, {}", v, err)),
            )?)),
            "maxptime" => Ok(Self::MaxPTime(c.parse_float_str::<f64, _, _>(
                f.attr_value,
                v,
                |err| {
                    SDPError::InvalidAttributeLine(format!("parse maxptime failed: {}, {}", v, err))
                },
            )?)),
            "rtpmap" => Ok(Self::RtpMap(c.scope_str(
                f.rtpmap,
                v,
                RtpMap::decode_text,
            )?)),
            "recvonly" | "sendrecv" | "sendonly" | "inactive" => {
                Ok(Self::MediaDirection(k.parse().unwrap()))
            }
            "orient" => Ok(Self::Orient(c.parse_from_str(f.attr_value, v, |e| e)?)),
            "type" => Ok(Self::Type(c.parse_from_str(f.attr_value, v, |e| e)?)),
            "charset" => Ok(Self::Charset(c.record_str(f.attr_value, v).to_owned())),
            "sdplang" => Ok(Self::SDPLang(c.record_str(f.attr_value, v).to_owned())),
            "lang" => Ok(Self::Lang(c.record_str(f.attr_value, v).to_owned())),
            "framerate" => Ok(Self::Framerate(c.parse_float_str::<f64, _, _>(
                f.attr_value,
                v,
                |err| {
                    SDPError::InvalidAttributeLine(format!(
                        "parse framerate failed: {}, {}",
                        v, err
                    ))
                },
            )?)),
            "quality" => Ok(Self::Quality(c.parse_uint_str::<u64, _, _>(
                f.attr_value,
                v,
                |err| {
                    SDPError::InvalidAttributeLine(format!("parse quality failed: {}, {}", v, err))
                },
            )?)),
            "fmtp" => {
                let fp = c.scope_str(f.fmtp, v, |fc| {
                    let fp_f = &FormatParameters::F;
                    let (first, second) = fc.remaining_str().split_once(' ').ok_or_else(|| {
                        SDPError::InvalidAttributeLine(format!("invalid fmtp: {}", v))
                    })?;
                    let fmt = fc.parse_uint_str::<u8, _, _>(fp_f.fmt, first, |err| {
                        SDPError::InvalidAttributeLine(format!(
                            "parse fmtp fmt failed: {}, {}",
                            first, err
                        ))
                    })?;
                    let params = fc.record_str(fp_f.params, second).to_owned();
                    fc.inspect_with_tracer(|tc| {
                        let codec_name = lookup_codec(fmt);
                        ext.inspect_fmtp_params(fmt, codec_name.as_deref(), second, tc);
                    });
                    Ok::<_, SDPError>(FormatParameters { fmt, params })
                })?;
                Ok(Self::Fmtp(fp))
            }
            _ => {
                let opt_val = if has_colon && !v.is_empty() {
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
        }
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
            Self::Trivial(trivial) => {
                if let Some(value) = &trivial.value {
                    write!(f, ":{}", value)?;
                }
                Ok(())
            }
        }
    }
}
