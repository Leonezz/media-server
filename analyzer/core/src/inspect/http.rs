//! Trace one captured HTTP/1 part in its own byte coordinates. The reconstructed
//! media stream has neither the headers nor the chunk framing.
use std::{borrow::Cow, collections::HashSet};

use tokio_util::bytes::Bytes;
use wire_codec::{
    BitCoding, BitSpan, ByteCursor, FieldSpec, NodeId, NodeStatus, StructSchema, SyntaxNode,
    SyntaxTree, SyntaxValue,
    WireCodecError::{self, InvalidData},
    WireCodecResult, WireInspectWith, WireSchema,
};

use crate::{AnalysisSession, ByteBacking, HttpPartKind, InspectTarget, PacketId, SourceId};

use super::InspectView;

#[derive(WireSchema)]
#[wire(name = "http")]
#[wire_scope(request_line)]
#[wire_scope(status_line)]
#[wire_scope(header)]
#[wire_scope(trailer)]
#[wire_scope(extension)]
#[wire_transient(method)]
#[wire_transient(target)]
#[wire_transient(version)]
#[wire_transient(status_code)]
#[wire_transient(reason_phrase)]
#[wire_transient(space)]
#[wire_transient(name)]
#[wire_transient(colon)]
#[wire_transient(whitespace)]
#[wire_transient(value)]
#[wire_transient(crlf)]
#[wire_transient(headers_end)]
#[wire_transient(trailers_end)]
#[wire_transient(chunk_size, hex)]
#[wire_transient(semicolon)]
#[wire_transient(equals)]
#[wire_transient(chunk_data)]
#[wire_transient(chunk_delimiter)]
#[wire_transient(body)]
#[wire_transient(packet)]
#[wire_transient(unparsed)]
struct Http;

pub(super) fn inspect(kind: HttpPartKind, bytes: &Bytes) -> (Bytes, SyntaxTree, Option<String>) {
    // Borrow the same bytes for delimiter lookahead instead of materializing
    // lines, normalizing whitespace or converting the entire message to UTF-8.
    super::from_report(
        bytes,
        Http::inspect_bytes_with(bytes.clone(), (kind, &bytes[..])),
    )
}

#[derive(Clone, Debug)]
pub(super) struct Payload {
    source: SourceId,
    // Same configuration transitions as the stream, in this HTTP part's coordinates.
    configs: crate::ingest::flv::FlvConfigs,
    parameters: crate::index::parameters::ParameterTimeline,
    node: NodeId,
    indexed_end: usize,
    expanded: HashSet<NodeId>,
}

impl Payload {
    pub(super) fn new(
        session: &AnalysisSession,
        target: InspectTarget,
        tree: &SyntaxTree,
    ) -> Option<Self> {
        let InspectTarget::Http(kind) = target else {
            return None;
        };
        let field = match kind {
            HttpPartKind::Chunk => Http::F.chunk_data,
            HttpPartKind::Body => Http::F.body,
            _ => return None,
        };
        let root = tree.root()?.id;
        let data = tree
            .nodes
            .iter()
            .find(|n| n.parent == Some(root) && n.desc == field.descriptor())?;
        Some(Self {
            source: session.source_id,
            configs: Default::default(),
            parameters: Default::default(),
            node: data.id,
            indexed_end: 0,
            expanded: HashSet::new(),
        })
    }
}

impl InspectView {
    /// Direct HTTP data field even when no media packet has completed yet.
    pub fn transport_payload(&self) -> Option<NodeId> {
        self.transport.as_ref().map(|payload| payload.node)
    }

    /// Append newly completed packet spans without renumbering any previously
    /// selected or expanded nodes. Gaps like PreviousTagSize stay on the data
    /// field, as does the FLV preamble.
    pub fn append_transport_packets(&mut self, session: &AnalysisSession, from: usize) -> bool {
        let Some(payload) = self.transport.as_mut() else {
            return false;
        };
        let ByteBacking::Http {
            transport_id, kind, ..
        } = self.backing
        else {
            return false;
        };
        if payload.source != session.source_id {
            return false;
        }
        let packets = session.transport_packet_range(transport_id);
        let first = packets.start.max(from).max(payload.indexed_end);
        if first >= packets.end {
            return false;
        }
        let Some(http) = session
            .transport_event(transport_id)
            .and_then(|e| e.http.as_ref())
        else {
            return false;
        };
        let data = &self.tree.nodes[payload.node.index()];
        if http.kind != kind
            || data.span.byte_range() != http.data_range
            || (!std::ptr::eq(http.bytes.as_ref(), self.raw_bytes.as_ref())
                && http.bytes != self.raw_bytes)
        {
            return false;
        }
        let depth = data.depth + 1;
        let before = self.tree.nodes.len();
        self.tree.nodes.reserve(packets.end - first);
        payload.indexed_end = packets.end;
        for packet in session.packets.range(first..packets.end) {
            let Some(local) = session.verified_packet_overlap(http, packet) else {
                continue;
            };
            // A full packet is a lazily expandable group. A cross-chunk fragment
            // is a normal byte leaf, not a malformed or truncated FLV tag.
            let (coding, value, meaning) = if local.len() == packet.byte_range.len() {
                payload
                    .configs
                    .record(local.start, session.flv_config_at(packet.byte_range.start));
                if packet
                    .frame_id
                    .and_then(|id| session.frame(id))
                    .is_some_and(|frame| {
                        matches!(frame.codec, crate::CodecKind::H264 | crate::CodecKind::Hevc)
                    })
                {
                    payload.parameters.record(
                        local.start,
                        session.video_parameters(packet.frame_id, packet.byte_range.start),
                    );
                }
                // Common tag types need no per-packet heap allocation.
                let protocol = match packet.protocol.as_str() {
                    "FLV-Audio" => Cow::Borrowed("FLV-Audio"),
                    "FLV-Video" => Cow::Borrowed("FLV-Video"),
                    "FLV-Script" => Cow::Borrowed("FLV-Script"),
                    "FLV-Tag" => Cow::Borrowed("FLV-Tag"),
                    other => Cow::Owned(other.to_owned()),
                };
                (BitCoding::Group, SyntaxValue::Group, protocol)
            } else {
                (
                    BitCoding::Blob,
                    SyntaxValue::BytesRange {
                        start: local.start as u32,
                        len: local.len() as u32,
                    },
                    Cow::Owned(format!("{} · partial", packet.protocol)),
                )
            };
            self.tree.nodes.push(SyntaxNode {
                id: NodeId(self.tree.nodes.len() as u32),
                parent: Some(payload.node),
                depth,
                desc: Http::F.packet.descriptor(),
                index: Some(packet.id.0),
                span: BitSpan::from_byte_range(local.start, local.end),
                coding,
                value,
                meaning: Some(meaning),
                status: NodeStatus::Ok,
            });
        }
        self.tree.nodes.len() != before
    }

    /// Packet ID and completeness for a packet node directly under HTTP data.
    /// Completeness stays true after the tag has been expanded.
    pub fn transport_packet(&self, node: NodeId) -> Option<(PacketId, bool)> {
        let packet = self.tree.get(node)?;
        if packet.parent? != self.transport_payload()? || packet.desc != Http::F.packet.descriptor()
        {
            return None;
        }
        Some((PacketId(packet.index?), packet.coding == BitCoding::Group))
    }

    /// Only packets whose bytes were verified against the captured payload.
    pub fn transport_packet_nodes(&self) -> impl Iterator<Item = (NodeId, PacketId)> + '_ {
        self.tree
            .nodes
            .iter()
            .filter_map(|node| self.transport_packet(node.id).map(|(id, _)| (node.id, id)))
    }

    /// Mount the same FLV syntax used by standalone packet inspection. All
    /// offsets remain local to the HTTP record, including nested codec fields.
    pub fn expand_transport_packet(&mut self, node: NodeId) -> bool {
        let Some((_, true)) = self.transport_packet(node) else {
            return false;
        };
        let Some(payload) = &mut self.transport else {
            return false;
        };
        if payload.expanded.contains(&node) {
            return false;
        }
        let span = self.tree.nodes[node.index()].span;
        let config = payload.configs.at(span.start.byte as usize);
        let (_, tag, _) = super::inspect_flv_tag_tree(
            &self.raw_bytes.slice(span.byte_range()),
            config,
            payload.parameters.at(span.start.byte as usize),
        );
        if self
            .tree
            .mount_subtree(node, span.start.byte, tag)
            .is_none()
        {
            return false;
        }
        payload.expanded.insert(node)
    }
}

impl WireInspectWith<(HttpPartKind, &[u8])> for Http {
    type Error = WireCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        (kind, raw): (HttpPartKind, &[u8]),
    ) -> WireCodecResult<Self> {
        let f = Self::F;
        c.label_scope(|| kind.label().into());
        let parsed = match kind {
            HttpPartKind::Request | HttpPartKind::Response => head(c, kind, raw),
            HttpPartKind::Chunk => chunk(c, raw),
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

fn chunk(c: &mut impl ByteCursor, raw: &[u8]) -> WireCodecResult<()> {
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
    if size == 0 {
        return fields(c, payload, true);
    }
    // Respect the declared length even if the data itself includes CRLF.
    // On EOF WireInspect keeps all available bytes in the truncated field.
    c.bytes(f.chunk_data, size)?;
    crlf(c, f.chunk_delimiter)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        EntityAnchor, HttpRecord, PayloadKind, SessionOrigin, TransportEvent, TransportId, demo,
        inspect_lineage_node,
    };
    use wire_codec::{BitHit, BitPos};

    fn view(kind: HttpPartKind, wire: &'static [u8]) -> InspectView {
        let session =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let backing = ByteBacking::Http {
            transport_id: TransportId(0),
            kind,
            bytes: Bytes::from_static(wire),
        };
        let view = super::super::inspect_target_bytes(
            &session,
            InspectTarget::Http(kind),
            kind.label(),
            backing,
            None,
        )
        .unwrap();
        assert_eq!(view.target, InspectTarget::Http(kind));
        assert_eq!(view.raw_bytes.as_ref(), wire);
        assert_eq!(view.tree.root().unwrap().span.byte_range(), 0..wire.len());
        // All bytes, including separators and the unparsed suffix on error, must
        // have exactly one terminal field with matching reverse lookup.
        let mut next = 0;
        for node in view
            .tree
            .nodes
            .iter()
            .filter(|node| node.coding != BitCoding::Group)
        {
            let span = node.span.byte_range();
            assert_eq!(span.start, next);
            next = span.end;
            for offset in span {
                assert_eq!(
                    view.tree.node_at_bit(BitPos::from_byte(offset)),
                    BitHit::Node(node.id)
                );
            }
        }
        assert_eq!(next, wire.len());
        view
    }

    fn field<'a>(v: &'a InspectView, path: &str) -> &'a [u8] {
        let field = v
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path}"));
        &v.raw_bytes[field.span.byte_range()]
    }

    #[test]
    fn http_dispatch_also_works_on_source_bytes_without_a_transport_event() {
        let session =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let target = InspectTarget::Http(HttpPartKind::Body);
        let v = super::super::inspect_target_bytes(
            &session,
            target,
            "Body",
            crate::ByteBacking::StreamSlice {
                outer_range: 0..3,
                layer_range: 0..3,
            },
            None,
        )
        .unwrap();
        assert_eq!(v.target, target);
        assert_eq!(field(&v, "body"), b"FLV");
        assert_eq!(
            v.transport_payload(),
            Some(v.tree.find_by_path("body").unwrap().id)
        );
        assert_eq!(v.payload_kind, PayloadKind::Binary);
    }

    #[test]
    fn request_preserves_target_duplicate_headers_separators_and_whitespace() {
        let v = view(HttpPartKind::Request, b"GET /stream?token=abc HTTP/1.1\r\nAuthorization:\t Basic eA== \t\r\nX-Tag: one:two\r\nX-Tag:\r\n\r\n");
        assert_eq!(v.payload_kind, PayloadKind::TextUtf8);
        assert_eq!(v.error_message, None);
        assert_eq!(field(&v, "request_line.method"), b"GET");
        assert_eq!(field(&v, "request_line.target"), b"/stream?token=abc");
        assert_eq!(field(&v, "request_line.version"), b"HTTP/1.1");
        assert_eq!(field(&v, "request_line.space[1]"), b" ");
        assert_eq!(field(&v, "request_line.crlf"), b"\r\n");
        assert_eq!(field(&v, "header[0].name"), b"Authorization");
        assert_eq!(field(&v, "header[0].colon"), b":");
        assert_eq!(field(&v, "header[0].whitespace"), b"\t ");
        assert_eq!(field(&v, "header[0].value"), b"Basic eA==");
        assert_eq!(field(&v, "header[1].value"), b"one:two");
        assert_eq!(field(&v, "header[2].value"), b"");
        assert_eq!(field(&v, "headers_end"), b"\r\n");
    }

    #[test]
    fn response_keeps_optional_reason_and_opaque_field_values() {
        let v = view(
            HttpPartKind::Response,
            b"HTTP/1.1  206 Partial Content\r\nX-Bin:\xff\r\n\r\n",
        );
        assert_eq!(v.error_message, None);
        assert_eq!(v.payload_kind, PayloadKind::Binary);
        assert_eq!(field(&v, "status_line.space[0]"), b"  ");
        assert_eq!(field(&v, "status_line.reason_phrase"), b"Partial Content");
        assert_eq!(
            v.tree.find_by_path("status_code").unwrap().value,
            SyntaxValue::UInt(206)
        );
        assert_eq!(field(&v, "header[0].value"), b"\xff");
        assert!(matches!(
            v.tree.find_by_path("header[0].value").unwrap().value,
            SyntaxValue::BytesRange { .. }
        ));
        let bare = view(
            HttpPartKind::Response,
            b"HTTP/1.1 200\r\nX-Test : ok\r\n\r\n",
        );
        assert_eq!(bare.error_message, None);
        assert!(bare.tree.find_by_path("reason_phrase").is_none());
        assert_eq!(field(&bare, "header[0].value"), b"ok");
    }

    #[test]
    fn chunk_extensions_binary_bodies_and_trailers_have_distinct_spans() {
        let data = view(
            HttpPartKind::Chunk,
            b"00a ; a = \"x;\\\"y\";flag;z=1\r\n\0\xff\r\n123456\r\n",
        );
        assert_eq!(data.error_message, None);
        assert_eq!(data.payload_kind, PayloadKind::Binary);
        assert_eq!(field(&data, "chunk_size"), b"00a");
        assert_eq!(
            data.tree.find_by_path("chunk_size").unwrap().value,
            SyntaxValue::UInt(10)
        );
        assert_eq!(field(&data, "extension[0].value"), b"\"x;\\\"y\"");
        assert_eq!(field(&data, "extension[1].name"), b"flag");
        assert_eq!(field(&data, "extension[2].value"), b"1");
        assert_eq!(field(&data, "crlf"), b"\r\n");
        assert_eq!(field(&data, "chunk_data"), b"\0\xff\r\n123456");
        assert_eq!(field(&data, "chunk_delimiter"), b"\r\n");
        let last = view(HttpPartKind::Chunk, b"0;done\r\nX-Sum: 1a\r\n\r\n");
        assert_eq!(last.error_message, None);
        assert_eq!(last.transport_payload(), None);
        assert_eq!(
            last.tree.find_by_path("chunk_size").unwrap().value,
            SyntaxValue::UInt(0)
        );
        assert_eq!(field(&last, "extension[0].name"), b"done");
        assert_eq!(field(&last, "trailer[0].value"), b"1a");
        assert_eq!(field(&last, "trailers_end"), b"\r\n");
        assert!(last.tree.find_by_path("chunk_data").is_none());
        let empty = view(HttpPartKind::Chunk, b"0\r\n\r\n");
        assert_eq!(empty.error_message, None);
        assert_eq!(field(&empty, "trailers_end"), b"\r\n");
        assert_eq!(empty.payload_kind, PayloadKind::Binary);
        let plain = view(HttpPartKind::Body, b"FLV");
        assert_eq!(field(&plain, "body"), b"FLV");
        assert_eq!(plain.payload_kind, PayloadKind::Binary);
        assert_eq!(
            plain.transport_payload(),
            Some(plain.tree.find_by_path("body").unwrap().id)
        );
    }

    #[test]
    fn plain_body_uses_global_ids_and_only_expands_tags_matching_the_source() {
        let raw = demo::build_demo_flv_bytes();
        let mut session = AnalysisSession::from_bytes("demo.flv", raw.clone(), None)
            .unwrap()
            .with_origin(SessionOrigin::ReconstructedFlv);
        let first = session.packets[1].byte_range.clone();
        let second = session.packets[2].byte_range.clone();
        let last = session.packets[3].byte_range.clone();
        let start = first.end - 3;
        let mut bytes = raw[start..last.end].to_vec();
        // Simulate a discarded tag shifting the mapping of a later video tag.
        bytes[last.start - start] ^= 1;
        let id = TransportId(0);
        session.transport.push(TransportEvent {
            id,
            index: 0,
            timestamp_us: 0,
            direction: "Rx".into(),
            protocol: "HTTP".into(),
            summary: "Body".into(),
            byte_range: 0..0,
            // The captured record's kind takes precedence over stale metadata.
            inspect_target: InspectTarget::Http(HttpPartKind::Request),
            http: Some(HttpRecord {
                kind: HttpPartKind::Body,
                chunk_number: None,
                data_range: 0..bytes.len(),
                media_range: Some(start..last.end),
                bytes: bytes.into(),
            }),
        });
        let lineage = session.resolve_lineage(EntityAnchor::Transport(id));
        assert_eq!(
            lineage.active_node().unwrap().target,
            InspectTarget::Http(HttpPartKind::Body)
        );
        let mut v = inspect_lineage_node(&session, lineage.active_node().unwrap()).unwrap();
        assert_eq!(v.target, InspectTarget::Http(HttpPartKind::Body));
        assert_eq!(v.payload_kind, PayloadKind::Binary);
        let payload = v.transport_payload().unwrap();
        let tail = v.tree.find_by_path("body.packet[1]").unwrap();
        assert_eq!(tail.span.byte_range(), 0..3);
        assert_eq!(v.transport_packet(tail.id), Some((PacketId(1), false)));
        let full = v.tree.find_by_path("body.packet[2]").unwrap();
        assert_eq!(full.meaning.as_deref(), Some("FLV-Audio"));
        assert_eq!(
            full.span.byte_range(),
            second.start - start..second.end - start
        );
        let full = full.id;
        assert_eq!(v.transport_packet(full), Some((PacketId(2), true)));
        assert!(v.tree.find_by_path("packet[3]").is_none());
        assert!(
            session
                .transport_packet_at(id, last.start - start)
                .is_none()
        );
        assert_eq!(
            v.tree.node_at_bit(BitPos::from_byte(last.start - start)),
            BitHit::Node(payload)
        );
        assert!(v.expand_transport_packet(full));
        assert_eq!(v.transport_payload(), Some(payload));
        let tag_type = v
            .tree
            .find_by_path("body.packet[2].flv_tag.tag_header.tag_flags.tag_type")
            .unwrap();
        assert_eq!(tag_type.value, SyntaxValue::UInt(8));
        assert_eq!(tag_type.span.start.byte as usize, second.start - start);
        assert_eq!(
            v.tree.node_at_bit(tag_type.span.start),
            BitHit::Node(tag_type.id)
        );
        assert!(v.tree.find_by_path("audio_object_type").is_some());
    }

    #[test]
    fn partial_chunk_keeps_data_and_reports_which_field_was_cut_short() {
        for (raw, expected_data, missing) in [
            (
                b"7\r\nFLV\r\n".as_slice(),
                b"FLV\r\n".as_slice(),
                "chunk_data",
            ),
            (b"3\r\nFLV", b"FLV", "chunk_delimiter"),
            (b"3\r\nFLV\r", b"FLV", "chunk_delimiter"),
        ] {
            let v = view(HttpPartKind::Chunk, raw);
            assert!(v.error_message.is_some());
            assert_eq!(field(&v, "chunk_data"), expected_data);
            let truncated = v.tree.find_by_path(missing).unwrap();
            assert_eq!(truncated.status, NodeStatus::Truncated);
            assert!(v.tree.diagnostics.iter().any(|d| d.node_id == truncated.id));
        }
    }

    #[test]
    fn malformed_or_truncated_parts_keep_the_original_bytes_and_report_failure() {
        use HttpPartKind::*;
        for (kind, raw) in [
            (Request, b"GET / HTTP/1.1\r\nBad\r\n\r\n".as_slice()),
            (Response, b"HTTP/1.1 200 OK\r\n"),
            (Chunk, b"10000000000000000\r\n"),
            (Chunk, b"2;key=\"unterminated\r\n"),
            (Chunk, b"2\r\nab\n\n"),
            (Chunk, b"0\r\n"),
            (Chunk, b"0\r\nX-Foo: 1\r\n"),
            (Chunk, b"0\r\n\r\nextra"),
            (Chunk, b"2\r\nab\r\nextra"),
        ] {
            let v = view(kind, raw);
            assert!(v.error_message.is_some());
            assert!(!v.tree.diagnostics.is_empty());
        }
    }
}
