//! Standard SRT `#!::...` Access Control `streamid` parser and formatter.
//!
//! Secrets (`s=...` session token, `u=...` username) are redacted in `Debug`.

use std::{collections::HashSet, fmt};
use wire_codec::{InspectLabel, StructSchema, TextCursor, TextInspect, WireSchema};

use crate::{
    errors::{SrtFormatError, SrtFormatResult},
    handshake::MAX_STREAM_ID_BYTES,
};

pub const STREAM_ID_PREFIX: &str = "#!::";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "srt.stream_mode", spec = media_standards::SRT_DRAFT_01, clause = "Appendix B.2")]
pub enum SrtStreamMode {
    /// The caller sends data to the listener.
    #[inspect(value = "publish")]
    Publish,
    /// The caller receives data from the listener, the default mode.
    #[default]
    #[inspect(value = "request")]
    Request,
    /// Data flows in both directions.
    #[inspect(value = "bidirectional")]
    Bidirectional,
}

const HOST: &str = "h";
const MODE: &str = "m";
const RESOURCE: &str = "r";
const SESSION: &str = "s";
const TYPE: &str = "t";
const USER: &str = "u";
const STREAM: &str = "stream";

// B.2 reserves other single letters. Extension names such as vendor_name
// stay unassigned by this table even when the parser preserves their values.
struct AccessKey;

impl wire_codec::InspectValues for AccessKey {
    const TABLE: &'static wire_codec::ValueTable = {
        use wire_codec::{RefRole, ValueInfo, ValueKey, ValueStatus, ValueTable};

        macro_rules! access_keys {
            ($($letter:literal),+ $(,)?) => {
                ValueTable::sorted([
                    assigned(HOST, "Host", "Host serving the resource."),
                    assigned(MODE, "Mode", "Direction of data transfer requested by the caller."),
                    assigned(RESOURCE, "Resource", "Resource selected at the listener."),
                    assigned(SESSION, "Session", "Temporary session identifier for verification."),
                    assigned(TYPE, "Type", "Purpose of the connection."),
                    assigned(USER, "User", "User or authorization name."),
                    $(ValueInfo {
                        key: ValueKey::Text($letter),
                        label: "Reserved",
                        summary: Some("Single-letter key reserved for future use."),
                        status: ValueStatus::Reserved,
                        refs: &[],
                    },)+
                ])
            };
        }

        const fn assigned(
            key: &'static str,
            label: &'static str,
            summary: &'static str,
        ) -> ValueInfo {
            ValueInfo {
                key: ValueKey::Text(key),
                label,
                summary: Some(summary),
                status: ValueStatus::Assigned,
                refs: &[],
            }
        }

        static TABLE: ValueTable = ValueTable::new(
            "srt.access_key",
            &[media_standards::SRT_DRAFT_01.reference(RefRole::ValueTable, Some("Appendix B.2"))],
            &access_keys![
                "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P",
                "Q", "R", "S", "T", "U", "V", "W", "X", "Y", "Z", "a", "b", "c", "d", "e", "f",
                "g", "i", "j", "k", "l", "n", "o", "p", "q", "v", "w", "x", "y", "z",
            ],
        );
        &TABLE
    };
}

wire_codec::value_table! {
    ResourceType, "srt.resource_type", media_standards::SRT_DRAFT_01, "Appendix B.2",
    [
        (Text("auth"), Assigned, "Authorization", "Exchange of authorization data."),
        (Text("file"), Assigned, "File", "File transfer with the file name in the resource field."),
        (Text(STREAM), Assigned, "Stream", "Application-defined stream, the default connection purpose."),
    ]
}

/// Unrecognized access-control fields are retained in input order. Only the
/// parser constructs these, so callers cannot inject duplicate reserved keys.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "srt_stream_extension", spec = media_standards::SRT_DRAFT_01)]
pub struct SrtStreamExtension {
    /// Additional key, including reserved single letters and application-defined names.
    #[wire(values = AccessKey)]
    key: String,
    /// Value associated with this parameter.
    #[wire(domain = Opaque)]
    value: String,
}

impl SrtStreamExtension {
    pub fn key(&self) -> &str {
        &self.key
    }
    pub fn value(&self) -> &str {
        &self.value
    }
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "srt_stream_id", spec = media_standards::SRT_DRAFT_01)]
#[wire_scope(parameter, doc = "An ordered key=value access-control parameter.")]
#[wire_transient(padding, domain = Reserved, doc = "Surrounding whitespace.")]
#[wire_transient(prefix, domain = Fixed, doc = "Access-control prefix #!::.")]
#[wire_transient(key, values = AccessKey, doc = "Selects the access-control field.")]
#[wire_transient(equals, domain = Fixed, doc = "Literal '=' between a key and its value.")]
#[wire_transient(comma, domain = Fixed, doc = "Literal ',' separating consecutive parameters.")]
#[wire_transient(stream, values = ResourceType, doc = "Connection purpose specified by the t parameter.")]
pub struct SrtStreamId {
    /// Name of the resource to publish or request.
    #[wire(domain = Text)]
    pub resource: String,
    /// Requested access mode for the resource.
    #[wire(values = SrtStreamMode)]
    pub mode: SrtStreamMode,
    /// User name for access to the resource.
    #[wire(domain = Text)]
    pub username: Option<String>,
    /// Session identifier assigned by the application.
    #[wire(domain = Identifier)]
    pub session_id: Option<String>,
    /// Virtual host for the requested resource.
    #[wire(domain = Identifier)]
    pub host: Option<String>,
    /// Additional parameters in source order.
    #[wire(domain = Structure)]
    pub extensions: Vec<SrtStreamExtension>,
}

impl fmt::Debug for SrtStreamId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SrtStreamId")
            .field("mode", &self.mode)
            .field("has_username", &self.username.is_some())
            .field("has_session_id", &self.session_id.is_some())
            .field("has_host", &self.host.is_some())
            .finish_non_exhaustive()
    }
}

impl TextInspect for SrtStreamId {
    type Error = SrtFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> SrtFormatResult<Self> {
        let f = &Self::F;
        let raw = c.remaining_str();
        if raw.len() > MAX_STREAM_ID_BYTES {
            return Err(SrtFormatError::StreamIdTooLong {
                len: raw.len(),
                limit: MAX_STREAM_ID_BYTES,
            });
        }
        let result = c.with_trimmed_str(f.padding, |c, text| {
            if text.is_empty() {
                return Err(SrtFormatError::InvalidStreamId("empty streamid"));
            }
            let mut sid = Self {
                resource: String::new(),
                mode: SrtStreamMode::Request,
                username: None,
                session_id: None,
                host: None,
                extensions: Vec::new(),
            };
            let Some(body) = text.strip_prefix(STREAM_ID_PREFIX) else {
                sid.resource = c.try_map_redacted_str(f.resource, text, |s| {
                    nonempty(s.trim_start_matches('/'), "empty resource path")
                })?;
                return Ok(sid);
            };
            c.record_str(f.prefix, &text[..STREAM_ID_PREFIX.len()]);
            if body.is_empty() {
                return Err(SrtFormatError::InvalidStreamId("empty #!:: body"));
            }
            let mut seen = HashSet::new();
            let mut pairs = wire_codec::DelimitedFields::new(body, ',', f.comma);
            let mut index = 0;
            while let Some(pair) = pairs.next(c) {
                c.scope_str_indexed(f.parameter, index, pair, |pc| {
                    let (key, value) = pair
                        .split_once('=')
                        .ok_or(SrtFormatError::InvalidStreamId("expected key=value pair"))?;
                    let field = match key {
                        RESOURCE | MODE | USER | SESSION | HOST | TYPE => f.key,
                        _ => SrtStreamExtension::F.key,
                    };
                    pc.try_map_str(field, key, |key| {
                        if key.is_empty() {
                            return Err(SrtFormatError::InvalidStreamId("empty key"));
                        }
                        if !seen.insert(key) {
                            return Err(SrtFormatError::DuplicateStreamIdKey);
                        }
                        Ok(())
                    })?;
                    pc.record_str(f.equals, &pair[key.len()..key.len() + 1]);
                    match key {
                        RESOURCE => {
                            sid.resource = pc.try_map_redacted_str(f.resource, value, |s| {
                                nonempty(s.trim_start_matches('/'), "empty resource")
                            })?
                        }
                        MODE => {
                            sid.mode = pc.try_map_str(f.mode, value, |s| match s {
                                "publish" => Ok(SrtStreamMode::Publish),
                                "request" => Ok(SrtStreamMode::Request),
                                "bidirectional" => Ok(SrtStreamMode::Bidirectional),
                                _ => Err(SrtFormatError::InvalidStreamId("unknown mode value")),
                            })?
                        }
                        USER => {
                            sid.username =
                                Some(pc.try_map_redacted_str(f.username, value, |s| {
                                    nonempty(s, "empty username")
                                })?)
                        }
                        SESSION => {
                            sid.session_id =
                                Some(pc.try_map_redacted_str(f.session_id, value, |s| {
                                    nonempty(s, "empty session_id")
                                })?)
                        }
                        HOST => {
                            sid.host = Some(pc.try_map_redacted_str(f.host, value, |s| {
                                nonempty(s, "empty host")
                            })?)
                        }
                        TYPE => pc.try_map_str(f.stream, value, |s| {
                            (s == STREAM)
                                .then_some(())
                                .ok_or(SrtFormatError::UnsupportedStreamIdType)
                        })?,
                        _ => sid.extensions.push(SrtStreamExtension {
                            key: key.to_owned(),
                            value: pc.try_map_redacted_str(
                                SrtStreamExtension::F.value,
                                value,
                                |s| Ok::<_, SrtFormatError>(s.to_owned()),
                            )?,
                        }),
                    }
                    Ok::<_, SrtFormatError>(())
                })?;
                index += 1;
            }
            if sid.resource.is_empty() {
                return Err(SrtFormatError::InvalidStreamId("missing r= resource key"));
            }
            Ok(sid)
        })?;
        c.take_bytes(raw.len())?;
        Ok(result)
    }
}

fn nonempty(value: &str, detail: &'static str) -> SrtFormatResult<String> {
    if value.is_empty() {
        Err(SrtFormatError::InvalidStreamId(detail))
    } else {
        Ok(value.to_owned())
    }
}

impl SrtStreamId {
    pub fn parse(raw: &str) -> SrtFormatResult<Self> {
        Self::parse_text(raw)
    }

    /// Split `resource` into `(app, stream)` segments (`"live/cam"` -> `("live", "cam")`).
    pub fn split_app_stream(&self) -> SrtFormatResult<(&str, &str)> {
        let (app, stream) = self
            .resource
            .split_once('/')
            .ok_or(SrtFormatError::InvalidStreamId("expected app/stream"))?;
        if app.is_empty() || stream.is_empty() || stream.contains('/') {
            return Err(SrtFormatError::InvalidStreamId("expected app/stream"));
        }
        Ok((app, stream))
    }

    /// Prefer canonical `#!::r=...,m=...` syntax. Omit the default request
    /// mode when it would exceed the handshake limit. A plain path that
    /// cannot fit or be represented in the key/value syntax stays plain.
    pub fn format_access_control(&self) -> String {
        let mode = match self.mode {
            SrtStreamMode::Publish => ",m=publish",
            SrtStreamMode::Request => ",m=request",
            SrtStreamMode::Bidirectional => ",m=bidirectional",
        };
        let mut out = format!("{STREAM_ID_PREFIX}r={}", self.resource);
        let resource_end = out.len();
        if let Some(u) = &self.username {
            out.push_str(",u=");
            out.push_str(u);
        }
        if let Some(s) = &self.session_id {
            out.push_str(",s=");
            out.push_str(s);
        }
        if let Some(h) = &self.host {
            out.push_str(",h=");
            out.push_str(h);
        }
        for extension in &self.extensions {
            out.push(',');
            out.push_str(extension.key());
            out.push('=');
            out.push_str(extension.value());
        }
        if self.mode == SrtStreamMode::Request {
            if out.len() == resource_end
                && (out.len() > MAX_STREAM_ID_BYTES || self.resource.contains(','))
            {
                // Parsing strips leading slashes. Restore a separator if
                // the path itself would be mistaken for a prefix or padding.
                if self.resource.starts_with(STREAM_ID_PREFIX)
                    || self.resource.starts_with(char::is_whitespace)
                {
                    return format!("/{}", self.resource);
                }
                return self.resource.clone();
            }
            if out.len() + mode.len() > MAX_STREAM_ID_BYTES {
                return out;
            }
        }
        out.insert_str(resource_end, mode);
        out
    }
}
