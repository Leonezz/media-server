//! RFC 8830: WebRTC MediaStream Identification in the Session Description Protocol
//! (`a=msid` media-level attribute and `a=msid-semantic` session-level attribute).
//!
//! ABNF (RFC 8830 §2 & §4, RFC 4566 §9):
//! ```text
//! msid-value          = msid-id [ SP msid-appdata ]
//! msid-id             = 1*64token-char ; or "-" for no associated MediaStream
//! msid-appdata        = 1*64token-char
//! msid-semantic-value = SP semantic-token *( SP identifier )
//! ```

use std::{fmt, str::FromStr};

use sdp_formats::{
    attributes::{SDPAttribute, SDPTrivialAttribute, extension::SdpAttributeExtension},
    errors::SDPError,
};

/// Returns `true` if `b` is a valid RFC 4566 §9 `token-char`:
/// `%x21 / %x23-27 / %x2A-2B / %x2D-2E / %x30-39 / %x41-5A / %x5E-7E`.
#[inline]
pub fn is_sdp_token_char(b: u8) -> bool {
    matches!(
        b,
        0x21 | 0x23..=0x27 | 0x2A..=0x2B | 0x2D..=0x2E | 0x30..=0x39 | 0x41..=0x5A | 0x5E..=0x7E
    )
}

/// Returns `true` if `s` satisfies RFC 8830 `1*64token-char`.
pub fn is_valid_msid_token(s: &str) -> bool {
    let bytes = s.as_bytes();
    (1..=64).contains(&bytes.len()) && bytes.iter().copied().all(is_sdp_token_char)
}

/// Sanitize an arbitrary application string (e.g. `"live/stream1"`) into a valid RFC 8830
/// `1*64token-char` identifier that is never empty and never the reserved `"-"` token.
pub fn sanitize_msid_token(raw: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(64));
    for b in raw.bytes() {
        if out.len() >= 64 {
            break;
        }
        if is_sdp_token_char(b) {
            out.push(b as char);
        } else {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// RFC 8830 §2 media-level `a=msid:<msid-id> [<msid-appdata>]` attribute.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Msid {
    pub id: String,
    pub appdata: Option<String>,
}

impl Msid {
    pub fn new(id: impl Into<String>, appdata: Option<String>) -> Self {
        Self {
            id: id.into(),
            appdata,
        }
    }

    pub fn with_track(stream_id: impl Into<String>, track_id: impl Into<String>) -> Self {
        Self {
            id: stream_id.into(),
            appdata: Some(track_id.into()),
        }
    }

    /// Construct `a=msid:- <track_id>` indicating a `MediaStreamTrack` with no `MediaStream`.
    pub fn no_stream(track_id: impl Into<String>) -> Self {
        Self {
            id: "-".to_owned(),
            appdata: Some(track_id.into()),
        }
    }

    /// Returns `true` when `id == "-"` (RFC 8830 §2: track is not associated with any `MediaStream`).
    pub fn is_no_stream(&self) -> bool {
        self.id == "-"
    }

    /// Associated `MediaStream.id`, or `None` when `id == "-"`.
    pub fn stream_id(&self) -> Option<&str> {
        (!self.is_no_stream()).then_some(self.id.as_str())
    }

    /// Associated `MediaStreamTrack.id` (`msid-appdata`), if present.
    pub fn track_id(&self) -> Option<&str> {
        self.appdata.as_deref()
    }

    /// Compact `<id>[ <appdata>]` representation without the `a=msid:` prefix.
    pub fn to_value_string(&self) -> String {
        match &self.appdata {
            Some(appdata) => format!("{} {}", self.id, appdata),
            None => self.id.clone(),
        }
    }
}

impl SdpAttributeExtension for Msid {
    fn attr_name() -> &'static str {
        "msid"
    }

    fn value(&self) -> Option<String> {
        Some(self.to_value_string())
    }

    fn into_value(self) -> Option<String> {
        if let Some(appdata) = self.appdata {
            Some([self.id, " ".to_string(), appdata].concat())
        } else {
            Some(self.id)
        }
    }

    fn into_attr(self) -> SDPAttribute {
        SDPAttribute::Trivial(SDPTrivialAttribute {
            name: Self::attr_name().to_owned(),
            value: self.into_value(),
        })
    }

    fn try_from_attr(attr: &SDPAttribute) -> Result<Self, SDPError> {
        match attr {
            SDPAttribute::Trivial(trivial) => trivial.try_into(),
            _ => Err(SDPError::InvalidAttributeExtension(format!(
                "{} not match {} extension",
                attr,
                Self::attr_name()
            ))),
        }
    }
}

#[derive(wire_codec::WireSchema)]
#[wire(name = "sdp_msid")]
#[wire_transient(id)]
#[wire_transient(appdata)]
struct MsidSchema;

impl wire_codec::TextInspect for Msid {
    type Error = String;
    const SCHEMA: &'static wire_codec::StructSchema = &MsidSchema::SCHEMA;

    fn decode_text<'a, C: wire_codec::TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &MsidSchema::F;
        let s = cursor.remaining_str();
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err("empty msid attribute".to_owned());
        }
        let mut parts = trimmed.split(' ');
        let id_tok = parts.next().unwrap();
        let id = cursor.try_map_str(f.id, id_tok, |tok| {
            if !is_valid_msid_token(tok) {
                return Err(format!("invalid msid-id token: '{}'", tok));
            }
            Ok(tok.to_owned())
        })?;
        let appdata = match parts.next() {
            Some(app) => {
                let app_str = cursor.try_map_str(f.appdata, app, |tok| {
                    if !is_valid_msid_token(tok) {
                        return Err(format!("invalid msid-appdata token: '{}'", tok));
                    }
                    Ok(tok.to_owned())
                })?;
                if parts.next().is_some() {
                    return Err(format!("unexpected trailing tokens in msid: '{}'", s));
                }
                Some(app_str)
            }
            None => None,
        };
        Ok(Self { id, appdata })
    }
}

impl FromStr for Msid {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        <Self as wire_codec::TextInspect>::parse_text(s)
    }
}

impl TryFrom<&SDPTrivialAttribute> for Msid {
    type Error = SDPError;

    fn try_from(value: &SDPTrivialAttribute) -> Result<Self, Self::Error> {
        if value.name != Self::attr_name() {
            return Err(SDPError::InvalidAttributeExtension(format!(
                "attr {} not match extension {}",
                value,
                Self::attr_name()
            )));
        }
        if let Some(v) = &value.value {
            return v.parse().map_err(SDPError::InvalidAttributeExtension);
        }
        Err(SDPError::InvalidAttributeExtension(
            "no value provided".to_owned(),
        ))
    }
}

impl fmt::Display for Msid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.clone().into_attr().fmt(f)
    }
}

/// Target stream identifier list in RFC 8830 §4 `a=msid-semantic`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MsidSemanticTargets {
    /// Wildcard `*` applying the semantic to all `a=msid` streams in the session.
    Wildcard,
    /// Explicit list of `msid-id` tokens (may be empty when no streams are sent or all tracks use `"-"`).
    Streams(Vec<String>),
}

/// RFC 8830 §4 session-level `a=msid-semantic: <semantic> [<id>... | *]` attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MsidSemantic {
    pub semantic: String,
    pub targets: MsidSemanticTargets,
}

impl MsidSemantic {
    /// Construct `a=msid-semantic: WMS` with no active outgoing `MediaStream` IDs.
    pub fn wms_empty() -> Self {
        Self {
            semantic: "WMS".to_owned(),
            targets: MsidSemanticTargets::Streams(Vec::new()),
        }
    }

    /// Construct `a=msid-semantic: WMS *`.
    pub fn wms_wildcard() -> Self {
        Self {
            semantic: "WMS".to_owned(),
            targets: MsidSemanticTargets::Wildcard,
        }
    }

    /// Construct `a=msid-semantic: WMS <id1> ...` deduplicating IDs in order and omitting `"-"`.
    pub fn wms_from_msids<'a>(msids: impl IntoIterator<Item = &'a Msid>) -> Self {
        let mut ids = Vec::new();
        for msid in msids {
            if let Some(stream_id) = msid.stream_id()
                && !ids.iter().any(|existing| existing == stream_id)
            {
                ids.push(stream_id.to_owned());
            }
        }
        Self {
            semantic: "WMS".to_owned(),
            targets: MsidSemanticTargets::Streams(ids),
        }
    }

    pub fn is_wms(&self) -> bool {
        self.semantic.eq_ignore_ascii_case("WMS")
    }

    /// Compact summary string (e.g. `"WMS stream1"` or `"WMS"`) for observability snapshots.
    pub fn to_summary_string(&self) -> String {
        match &self.targets {
            MsidSemanticTargets::Wildcard => format!("{} *", self.semantic),
            MsidSemanticTargets::Streams(ids) if ids.is_empty() => self.semantic.clone(),
            MsidSemanticTargets::Streams(ids) => format!("{} {}", self.semantic, ids.join(" ")),
        }
    }
}

impl SdpAttributeExtension for MsidSemantic {
    fn attr_name() -> &'static str {
        "msid-semantic"
    }

    fn value(&self) -> Option<String> {
        // RFC 8830 §4 ABNF: `msid-semantic-value = SP semantic-token *( SP identifier )`
        Some(format!(" {}", self.to_summary_string()))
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
                    SDPError::InvalidAttributeExtension("missing value for msid-semantic".into())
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

impl FromStr for MsidSemantic {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.split_whitespace();
        let semantic = parts
            .next()
            .ok_or_else(|| "empty msid-semantic value".to_owned())?;
        if !is_valid_msid_token(semantic) {
            return Err(format!("invalid msid-semantic token: '{}'", semantic));
        }
        let rest: Vec<&str> = parts.collect();
        let targets = if rest.len() == 1 && rest[0] == "*" {
            MsidSemanticTargets::Wildcard
        } else {
            let mut streams = Vec::with_capacity(rest.len());
            for tok in rest {
                if tok == "-" || !is_valid_msid_token(tok) {
                    return Err(format!(
                        "invalid stream identifier '{}' in msid-semantic",
                        tok
                    ));
                }
                if !streams.iter().any(|existing| existing == tok) {
                    streams.push(tok.to_owned());
                }
            }
            MsidSemanticTargets::Streams(streams)
        };
        Ok(Self {
            semantic: semantic.to_owned(),
            targets,
        })
    }
}

impl fmt::Display for MsidSemantic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.clone().into_attr().fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_msid_rfc8830_validation_no_stream_and_sanitization() {
        let msid: Msid = "stream_1 {track-0}".parse().unwrap();
        assert_eq!(msid.stream_id(), Some("stream_1"));
        assert_eq!(msid.track_id(), Some("{track-0}"));
        assert!(!msid.is_no_stream());

        let no_stream = Msid::no_stream("cam-track");
        assert!(no_stream.is_no_stream());
        assert_eq!(no_stream.stream_id(), None);
        assert_eq!(no_stream.track_id(), Some("cam-track"));
        assert_eq!(no_stream.into_attr().to_string(), "msid:- cam-track");

        // Slash, colon, empty, >64 chars, and 3-token values are rejected per RFC 8830 §2
        assert!("live/stream1 video0".parse::<Msid>().is_err());
        assert!("live:stream1 video0".parse::<Msid>().is_err());
        assert!("stream1 video0 extra".parse::<Msid>().is_err());
        assert!("".parse::<Msid>().is_err());
        let too_long = "a".repeat(65);
        assert!(too_long.parse::<Msid>().is_err());

        assert_eq!(
            sanitize_msid_token("live/test:01", "fallback"),
            "live-test-01"
        );
        assert_eq!(sanitize_msid_token("///", "fallback"), "fallback");
    }

    #[test]
    fn test_msid_semantic_parse_and_wms_dedup() {
        // Accepts both standard leading-space and compact forms
        let parsed: MsidSemantic = " WMS streamA streamB streamA".parse().unwrap();
        assert!(parsed.is_wms());
        assert_eq!(
            parsed.targets,
            MsidSemanticTargets::Streams(vec!["streamA".to_owned(), "streamB".to_owned()])
        );
        assert_eq!(
            parsed.into_attr().to_string(),
            "msid-semantic: WMS streamA streamB"
        );

        let wildcard: MsidSemantic = "WMS *".parse().unwrap();
        assert_eq!(wildcard.targets, MsidSemanticTargets::Wildcard);

        // `wms_from_msids` skips `"-"` no-stream entries and deduplicates
        let msids = [
            Msid::no_stream("v0"),
            Msid::with_track("obs-stream", "v1"),
            Msid::with_track("obs-stream", "a1"),
        ];
        let sem = MsidSemantic::wms_from_msids(&msids);
        assert_eq!(sem.into_attr().to_string(), "msid-semantic: WMS obs-stream");

        let empty_sem = MsidSemantic::wms_from_msids(&[Msid::no_stream("v0")]);
        assert_eq!(empty_sem.into_attr().to_string(), "msid-semantic: WMS");
    }
}
