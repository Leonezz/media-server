//! Trace one captured HTTP/1 part in its own byte coordinates. The reconstructed
//! media stream has neither the headers nor the chunk framing.

use tokio_util::bytes::Bytes;
use wire_codec::{
    ByteCursor, FieldSpec, StructSchema, SyntaxTree, SyntaxValue,
    WireCodecError::{self, InvalidData},
    WireCodecResult, WireInspectWith, WireSchema,
};

use crate::{HttpPartKind, InspectTarget};

#[derive(WireSchema)]
#[wire(name = "http", spec = media_standards::RFC9112, syntax = "2.1")]
#[wire_scope(
    request_line,
    syntax = "3",
    doc = "Request start line containing the method, request target and HTTP version."
)]
#[wire_scope(
    status_line,
    syntax = "4",
    doc = "Response start line containing the HTTP version, status code and optional reason phrase."
)]
#[wire_scope(
    header,
    syntax = "5",
    doc = "A field line in the header section before the message body."
)]
#[wire_scope(
    trailer,
    syntax = "7.1.2",
    doc = "A field line in the trailer section after the last chunk."
)]
#[wire_scope(
    extension,
    syntax = "7.1.1",
    doc = "A named chunk extension with an optional token or quoted-string value."
)]
#[wire_transient(
    method,
    syntax = "3.1",
    doc = "Case-sensitive token identifying the operation requested on the target resource."
)]
#[wire_transient(
    target,
    syntax = "3.2",
    doc = "Request target in origin, absolute, authority or asterisk form."
)]
#[wire_transient(
    version,
    syntax = "2.3",
    doc = "Protocol name and major and minor HTTP version numbers in the start line."
)]
#[wire_transient(
    status_code,
    syntax = "4",
    doc = "Three-digit code describing the result of the request."
)]
#[wire_transient(
    reason_phrase,
    syntax = "4",
    doc = "Optional human-readable text following the status code."
)]
#[wire_transient(
    space,
    syntax = "3",
    syntax = "4",
    doc = "Separator between components of a request line or status line."
)]
#[wire_transient(
    name,
    syntax = "5",
    syntax = "7.1.1",
    doc = "Token naming a field or a chunk extension."
)]
#[wire_transient(
    colon,
    syntax = "5",
    doc = "Delimiter separating a field name from its value."
)]
#[wire_transient(
    whitespace,
    syntax = "5",
    syntax = "7.1.1",
    doc = "Space or horizontal tab characters around a field value or chunk extension delimiter."
)]
#[wire_transient(
    value,
    syntax = "5",
    syntax = "7.1.1",
    doc = "Field value or chunk extension value associated with the preceding name."
)]
#[wire_transient(crlf, doc = "Carriage return and line feed terminating an HTTP line.")]
#[wire_transient(
    headers_end,
    syntax = "2.1",
    doc = "Empty line terminating the header section."
)]
#[wire_transient(
    trailers_end,
    syntax = "7.1",
    doc = "Empty line terminating the trailer section and the chunked body."
)]
#[wire_transient(
    chunk_size, hex, quantity = PayloadBytes, unit = "bytes", syntax = "7.1",
    doc = "Hexadecimal number of chunk data octets, excluding the size line, extensions and delimiters.",
    note = "Zero ends the chunk sequence. Trailers can follow."
)]
#[wire_transient(
    semicolon,
    syntax = "7.1.1",
    doc = "Delimiter introducing a chunk extension."
)]
#[wire_transient(
    equals,
    syntax = "7.1.1",
    doc = "Delimiter introducing the value of a chunk extension."
)]
#[wire_transient(
    chunk_data,
    syntax = "7.1",
    doc = "Chunk data, independent of media packet boundaries."
)]
#[wire_transient(
    chunk_delimiter,
    syntax = "7.1",
    doc = "CRLF following the chunk data, outside the payload."
)]
#[wire_transient(
    body,
    syntax = "6",
    doc = "Octets of the message body after the header section."
)]
#[wire_transient(
    packet,
    local,
    doc = "Part of an indexed media packet mapped to these HTTP payload bytes."
)]
#[wire_transient(
    unparsed,
    local,
    doc = "Retained suffix outside the successfully inspected HTTP fields."
)]
struct Http;

pub fn inspect(kind: HttpPartKind, bytes: &Bytes) -> (Bytes, SyntaxTree, Option<String>) {
    // Borrow the same bytes for delimiter lookahead instead of materializing
    // lines, normalizing whitespace or converting the entire message to UTF-8.
    super::from_report(
        bytes,
        Http::inspect_bytes_with(bytes.clone(), (kind, &bytes[..])),
    )
}

pub(super) fn payload(target: InspectTarget, tree: &SyntaxTree) -> Option<super::TransportPayload> {
    let kind = HttpPartKind::from_target(target)?;
    let field = match kind {
        HttpPartKind::Chunk | HttpPartKind::ChunkData => Http::F.chunk_data,
        HttpPartKind::Body => Http::F.body,
        _ => return None,
    };
    let root = tree.root()?.id;
    let data = tree
        .nodes
        .iter()
        .find(|n| n.parent == Some(root) && n.desc == field.descriptor())?;
    Some(super::TransportPayload::new(data.id, Http::F.packet))
}

impl WireInspectWith<(HttpPartKind, &[u8])> for Http {
    type Error = WireCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        (kind, raw): (HttpPartKind, &[u8]),
    ) -> WireCodecResult<Self> {
        let f = Self::F;
        c.label_scope(|| kind.wire().label.into());
        let parsed = match kind {
            HttpPartKind::Request | HttpPartKind::Response => head(c, kind, raw),
            HttpPartKind::Chunk => chunk(c, raw),
            HttpPartKind::ChunkSize => chunk_head(c, raw).map(|_| ()),
            HttpPartKind::ChunkData => {
                c.remaining_bytes(f.chunk_data);
                Ok(())
            }
            HttpPartKind::ChunkDelimiter => crlf(c, f.chunk_delimiter),
            HttpPartKind::Trailers => fields(c, raw, true),
            HttpPartKind::Body => {
                c.remaining_bytes(f.body);
                Ok(())
            }
        };
        // A truncated field already owns the available suffix in the diagnostic
        // tree, although the failed read did not consume it.
        if c.has_remaining() && !matches!(parsed, Err(WireCodecError::UnexpectedEof { .. })) {
            // On a malformed part retain the exact failing suffix
            // so Hex can still resolve every byte, even after the last parsed field.
            c.remaining_bytes(f.unparsed);
            parsed?;
            return Err(InvalidData("unexpected bytes after HTTP part"));
        }
        parsed?;
        Ok(Self)
    }
}

// Bound the number of textual fields independently of the capture byte budget.
const MAX_FIELDS: u32 = 16_384;

fn text(c: &mut impl ByteCursor, field: FieldSpec, len: usize) -> WireCodecResult<()> {
    let bytes = c.bytes(field, len)?;
    // Field values and reason phrases can contain non-UTF-8 octets (obs-text).
    // Leave their BytesRange intact rather than manufacturing replacement text.
    if let Ok(s) = std::str::from_utf8(&bytes) {
        c.annotate_field(field, || (SyntaxValue::Text(s.to_owned().into()), None));
    }
    Ok(())
}

fn crlf(c: &mut impl ByteCursor, field: FieldSpec) -> WireCodecResult<()> {
    c.try_map_array(field, |raw: [u8; 2]| {
        if raw == *b"\r\n" {
            Ok(())
        } else {
            Err(InvalidData("expected HTTP CRLF"))
        }
    })?;
    c.annotate_field(field, || (SyntaxValue::Text(r"\r\n".into()), None));
    Ok(())
}

fn line(raw: &[u8]) -> WireCodecResult<(&[u8], &[u8])> {
    let n = raw
        .iter()
        .position(|&b| matches!(b, b'\r' | b'\n'))
        .unwrap_or(raw.len());
    let tail = raw[n..]
        .strip_prefix(b"\r\n")
        .ok_or(InvalidData("missing HTTP CRLF"))?;
    Ok((&raw[..n], tail))
}

fn token(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

fn whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\t')
}

fn skip_ws<'a>(c: &mut impl ByteCursor, raw: &'a [u8]) -> WireCodecResult<&'a [u8]> {
    let n = raw.iter().take_while(|&&b| whitespace(b)).count();
    if n > 0 {
        text(c, Http::F.whitespace, n)?;
    }
    Ok(&raw[n..])
}

fn word(raw: &[u8]) -> (&[u8], &[u8]) {
    raw.split_at(raw.iter().position(|&b| whitespace(b)).unwrap_or(raw.len()))
}

fn spaces<'a>(c: &mut impl ByteCursor, index: u32, raw: &'a [u8]) -> WireCodecResult<&'a [u8]> {
    let n = raw.iter().take_while(|&&b| whitespace(b)).count();
    if n > 0 {
        c.bytes_indexed(Http::F.space, index, n)?;
    }
    Ok(&raw[n..])
}

fn start_line(c: &mut impl ByteCursor, request: bool, raw: &[u8]) -> WireCodecResult<()> {
    let f = Http::F;
    let (first, rest) = word(raw);
    let first_field = if request { f.method } else { f.version };
    if first.is_empty()
        || (request && !first.iter().copied().all(token))
        || (!request && !first.starts_with(b"HTTP/"))
    {
        return Err(InvalidData("invalid HTTP start line"));
    }
    text(c, first_field, first.len())?;
    let (second, rest) = word(spaces(c, 0, rest)?);
    if request {
        if second.is_empty() {
            return Err(InvalidData("missing HTTP request target"));
        }
        text(c, f.target, second.len())?;
        let version = spaces(c, 1, rest)?;
        if !version.starts_with(b"HTTP/") || version.iter().copied().any(whitespace) {
            return Err(InvalidData("invalid HTTP request version"));
        }
        text(c, f.version, version.len())?;
    } else {
        if second.len() != 3 || !second.iter().all(u8::is_ascii_digit) {
            return Err(InvalidData("invalid HTTP status code"));
        }
        let status = second
            .iter()
            .fold(0u64, |v, b| v * 10 + u64::from(b - b'0'));
        c.bytes(f.status_code, second.len())?;
        c.annotate_field(f.status_code, || (SyntaxValue::UInt(status), None));
        // Some servers omit both the reason phrase and its preceding space.
        if !rest.is_empty() {
            let reason = spaces(c, 1, rest)?;
            text(c, f.reason_phrase, reason.len())?;
        }
    }
    crlf(c, f.crlf)
}

fn head(c: &mut impl ByteCursor, kind: HttpPartKind, raw: &[u8]) -> WireCodecResult<()> {
    let f = Http::F;
    let (start, rest) = line(raw)?;
    let request = kind == HttpPartKind::Request;
    let scope = if request {
        f.request_line
    } else {
        f.status_line
    };
    c.scope(scope, |c| start_line(c, request, start))?;
    fields(c, rest, false)
}

fn fields(c: &mut impl ByteCursor, mut raw: &[u8], trailers: bool) -> WireCodecResult<()> {
    let f = Http::F;
    let scope = if trailers { f.trailer } else { f.header };
    let mut index = 0;
    loop {
        let (field, rest) = line(raw)?;
        if field.is_empty() {
            return crlf(
                c,
                if trailers {
                    f.trailers_end
                } else {
                    f.headers_end
                },
            );
        }
        if index == MAX_FIELDS {
            return Err(InvalidData("HTTP header inspection limit exceeded"));
        }
        c.scope_indexed(scope, index, |c| {
            let colon = field
                .iter()
                .position(|&b| b == b':')
                .ok_or(InvalidData("missing HTTP field colon"))?;
            let name = skip_ws(c, &field[..colon])?;
            let (name, space) = word(name);
            if name.is_empty()
                || !name.iter().copied().all(token)
                || !space.iter().copied().all(whitespace)
            {
                return Err(InvalidData("invalid HTTP field name"));
            }
            text(c, f.name, name.len())?;
            if let Ok(name) = std::str::from_utf8(name) {
                c.label_scope(|| name.to_owned().into());
            }
            skip_ws(c, space)?;
            text(c, f.colon, 1)?;
            let value = skip_ws(c, &field[colon + 1..])?;
            let len = value
                .iter()
                .rposition(|&b| !whitespace(b))
                .map_or(0, |i| i + 1);
            text(c, f.value, len)?;
            skip_ws(c, &value[len..])?;
            crlf(c, f.crlf)
        })?;
        index += 1;
        raw = rest;
    }
}

// An extension's quoted-string can contain semicolons, spaces and escaped quotes.
fn extension_value_len(raw: &[u8]) -> WireCodecResult<usize> {
    if !raw.starts_with(b"\"") {
        let len = raw.iter().take_while(|&&b| token(b)).count();
        return if len > 0 {
            Ok(len)
        } else {
            Err(InvalidData("missing chunk extension value"))
        };
    }
    let mut escaped = false;
    for (i, &b) in raw.iter().enumerate().skip(1) {
        if escaped {
            escaped = false;
        } else if b == b'\\' {
            escaped = true;
        } else if b == b'"' {
            return Ok(i + 1);
        }
    }
    Err(InvalidData("unterminated chunk extension value"))
}

fn chunk_head<'a>(c: &mut impl ByteCursor, raw: &'a [u8]) -> WireCodecResult<(usize, &'a [u8])> {
    let f = Http::F;
    let (size_line, payload) = line(raw)?;
    let size_line = skip_ws(c, size_line)?;
    let digits = size_line
        .iter()
        .take_while(|b| b.is_ascii_hexdigit())
        .count();
    let size = std::str::from_utf8(&size_line[..digits])
        .ok()
        .and_then(|s| usize::from_str_radix(s, 16).ok())
        .ok_or(InvalidData("invalid or overflowing HTTP chunk size"))?;
    c.bytes(f.chunk_size, digits)?;
    c.annotate_field(f.chunk_size, || {
        (
            SyntaxValue::UInt(size as u64),
            Some(format!("{size} bytes").into()),
        )
    });
    let mut rest = skip_ws(c, &size_line[digits..])?;
    let mut index = 0;
    while !rest.is_empty() {
        if index == MAX_FIELDS {
            return Err(InvalidData(
                "HTTP chunk extension inspection limit exceeded",
            ));
        }
        rest = c.scope_indexed(f.extension, index, |c| {
            let after = rest
                .strip_prefix(b";")
                .ok_or(InvalidData("expected chunk extension separator"))?;
            text(c, f.semicolon, 1)?;
            let name = skip_ws(c, after)?;
            let len = name.iter().take_while(|&&b| token(b)).count();
            if len == 0 {
                return Err(InvalidData("missing chunk extension name"));
            }
            text(c, f.name, len)?;
            let next = skip_ws(c, &name[len..])?;
            let Some(after) = next.strip_prefix(b"=") else {
                return Ok(next);
            };
            text(c, f.equals, 1)?;
            let value = skip_ws(c, after)?;
            let len = extension_value_len(value)?;
            text(c, f.value, len)?;
            skip_ws(c, &value[len..])
        })?;
        index += 1;
    }
    crlf(c, f.crlf)?;
    Ok((size, payload))
}

fn chunk(c: &mut impl ByteCursor, raw: &[u8]) -> WireCodecResult<()> {
    let f = Http::F;
    let (size, payload) = chunk_head(c, raw)?;
    if size == 0 {
        return fields(c, payload, true);
    }
    // Respect the declared length even if the data itself includes CRLF.
    // On EOF WireInspect keeps all available bytes in the truncated field.
    c.bytes(f.chunk_data, size)?;
    crlf(c, f.chunk_delimiter)
}
