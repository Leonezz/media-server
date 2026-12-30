//! RFC 9204 QPACK zero-dynamic-table (`MAX_TABLE_CAPACITY = 0`) encoder/decoder
//! with RFC 7541 Appendix B canonical Huffman decoding for HTTP/3 Extended CONNECT.

use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, ComputedSpec, FieldSpec, InspectValues, RefRole,
    SyntaxValue, ValueInfo, ValueKey, ValueStatus, ValueTable, WireSchema,
};

use crate::errors::{MoqFormatError, MoqFormatResult};

use super::{MAX_FIELD_SECTION_SIZE, framing};

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "field_line", spec = media_standards::RFC9204, syntax = "4.5")]
pub struct HeaderField {
    /// HTTP field name supplied by a table reference or a literal string.
    #[wire(domain = Text)]
    pub name: String,
    /// HTTP field value interpreted according to its decoded field name.
    #[wire(domain = Contextual)]
    pub value: String,
}

impl std::fmt::Debug for HeaderField {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeaderField")
            .field("name_bytes", &self.name.len())
            .field("value_bytes", &self.value.len())
            .finish()
    }
}

impl HeaderField {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
        }
    }
}

/// RFC 9114 §4.2.2 includes 32 bytes of overhead for each field line.
fn add_field(size: u64, field: &HeaderField, max: u64) -> MoqFormatResult<u64> {
    const FIELD_OVERHEAD: u64 = 32;
    let length = size
        .saturating_add(FIELD_OVERHEAD)
        .saturating_add(field.name.len() as u64)
        .saturating_add(field.value.len() as u64);
    if length > max {
        return Err(MoqFormatError::FieldLengthExceeded {
            field: "h3.field_section",
            length,
            max,
        });
    }
    Ok(length)
}

pub(super) fn check_field_section_size(headers: &[HeaderField], max: u64) -> MoqFormatResult<()> {
    headers
        .iter()
        .try_fold(0, |size, field| add_field(size, field, max))?;
    Ok(())
}

/// RFC 7541 §5.1 stores the excess over the all-ones prefix as a ULEB128.
fn read_prefix_int<C: ByteCursor>(
    cursor: &mut C,
    field: FieldSpec,
    prefix_bits: u32,
    prefix: u64,
) -> MoqFormatResult<u64> {
    if prefix != (1 << prefix_bits) - 1 {
        return Ok(prefix);
    }
    let extra = cursor.uleb128(field)?;
    prefix
        .checked_add(extra)
        .ok_or_else(|| framing("QPACK prefix integer overflow"))
}

fn write_prefix_int(writer: &mut ByteWriter<'_>, prefix_bits: u8, flags: u8, mut value: u64) {
    let mask = (1u64 << prefix_bits) - 1;
    if value < mask {
        writer.write_u8(flags | (value as u8));
        return;
    }
    writer.write_u8(flags | (mask as u8));
    value -= mask;
    writer.write_uleb128(value);
}

fn read_qpack_string<C: ByteCursor>(
    cursor: &mut C,
    field: FieldSpec,
    huffman: bool,
    length: u64,
) -> MoqFormatResult<String> {
    // The longest RFC 7541 code is 30 bits. Reject impossible lengths
    // before allocating storage, even for a caller outside an H3 frame.
    let max = if huffman {
        MAX_FIELD_SECTION_SIZE * 4
    } else {
        MAX_FIELD_SECTION_SIZE
    };
    if length > max {
        return Err(MoqFormatError::FieldLengthExceeded {
            field: "qpack.string",
            length,
            max,
        });
    }
    cursor.try_map_bytes(field, length as usize, |raw| {
        let bytes = if huffman {
            huffman_decode(&raw)?
        } else {
            raw.to_vec()
        };
        String::from_utf8(bytes).map_err(|e| MoqFormatError::InvalidUtf8 {
            field: "qpack.string",
            source: e.utf8_error(),
        })
    })
}

fn write_literal_plain_str(writer: &mut ByteWriter<'_>, flags: u8, len_prefix_bits: u8, s: &str) {
    let bytes = s.as_bytes();
    write_prefix_int(writer, len_prefix_bits, flags, bytes.len() as u64);
    writer.write_slice(bytes);
}

/// Encode a stateless QPACK Field Section (`Required Insert Count = 0`, `Base = 0`).
pub fn encode_qpack_headers(headers: &[HeaderField], writer: &mut ByteWriter<'_>) {
    // Prefix: Required Insert Count = 0, Delta Base = 0
    writer.write_u8(0x00);
    writer.write_u8(0x00);

    for h in headers {
        if h.name == ":status" && h.value == "200" {
            // Static table index 25 (:status = 200): 0b11_011001 = 0xD9
            writer.write_u8(0xC0 | 25);
        } else if h.name == ":method" && h.value == "CONNECT" {
            // Static table index 15 (:method = CONNECT): 0b11_001111 = 0xCF
            writer.write_u8(0xC0 | 15);
        } else if h.name == ":scheme" && h.value == "https" {
            // Static table index 23 (:scheme = https): 0b11_010111 = 0xD7
            writer.write_u8(0xC0 | 23);
        } else {
            // Literal Field Line With Literal Name (`0b001_0_0_xxx`, N=0, H_name=0, 3-bit name len)
            let lower_name = h.name.to_ascii_lowercase();
            write_literal_plain_str(writer, 0x20, 3, &lower_name);
            write_literal_plain_str(writer, 0x00, 7, &h.value);
        }
    }
}

/// Decode a stateless QPACK Field Section (Required Insert Count == 0).
pub fn decode_qpack_headers<B: Buf + Clone>(
    reader: &mut ByteReader<B>,
) -> MoqFormatResult<Vec<HeaderField>> {
    decode_field_section(reader)
}

#[derive(WireSchema)]
#[wire(name = "qpack_section_prefix", spec = media_standards::RFC9204, syntax = "4.5.1")]
#[wire_scope(
    base,
    syntax = "4.5.1.2",
    doc = "Sign bit and seven-bit integer prefix used to reconstruct the Base."
)]
struct FieldSectionPrefix {
    /// Encoded Required Insert Count, zero when the section has no dynamic references.
    #[wire(domain = Numeric, syntax = "4.5.1.1")]
    required_insert_count: u64,
    /// Set when the Base is less than the Required Insert Count.
    #[wire(domain = Flag, syntax = "4.5.1.2")]
    negative: bool,
    /// Distance from the Required Insert Count to the Base, minus one for a negative sign.
    #[wire(domain = Numeric, syntax = "4.5.1.2")]
    delta_base: u64,
}

impl FieldSectionPrefix {
    fn read<C: ByteCursor>(cursor: &mut C) -> MoqFormatResult<Self> {
        let f = &Self::F;
        let required_insert_count = cursor.u8(f.required_insert_count)?;
        let required_insert_count = read_prefix_int(
            cursor,
            f.required_insert_count,
            8,
            required_insert_count.into(),
        )?;
        let (negative, delta) = cursor.msb_fields::<1, _, _, MoqFormatError, _>(f.base, |b| {
            Ok((b.bit(f.negative)?, b.bits(f.delta_base, 7)?))
        })?;
        let delta_base = read_prefix_int(cursor, f.delta_base, 7, delta)?;
        Ok(Self {
            required_insert_count,
            negative,
            delta_base,
        })
    }

    fn validate(self) -> MoqFormatResult<()> {
        if self.required_insert_count != 0 {
            return Err(framing("dynamic QPACK table disallowed"));
        }
        // With a zero insert count, any negative Delta Base underflows.
        // A positive Base does not affect static references (§4.5.1.2).
        if self.negative || self.delta_base >= 1 << 62 {
            return Err(framing("invalid QPACK Base"));
        }
        Ok(())
    }
}

#[derive(WireSchema)]
#[wire(name = "static_reference", spec = media_standards::RFC9204, syntax = "4.5.2")]
#[wire_transient(
    static_table,
    domain = Flag,
    doc = "A set T bit selects the static table for the entire field line."
)]
#[wire_computed(
    resolved_index,
    values = StaticReference,
    doc = "Complete static table index supplying both the field name and its value."
)]
struct StaticReference {
    /// Six-bit field line index prefix or its continuation.
    #[wire(domain = Numeric, semantics = "3.1")]
    index: u64,
}

#[derive(WireSchema)]
#[wire(name = "static_name_reference", spec = media_standards::RFC9204, syntax = "4.5.4")]
#[wire_transient(
    static_table,
    domain = Flag,
    doc = "A set T bit selects the static table for the field name."
)]
#[wire_computed(
    resolved_index,
    values = StaticNameReference,
    doc = "Complete static table index supplying only the name of a literal field line."
)]
struct StaticNameReference {
    /// Four-bit name index prefix or its continuation.
    #[wire(domain = Numeric, semantics = "3.1")]
    index: u64,
}

const FIELD_INDEX_BITS: u32 = 6;
const NAME_INDEX_BITS: u32 = 4;

fn read_static_index(
    b: &mut impl BitCursor,
    table: FieldSpec,
    index: FieldSpec,
    bits: u32,
) -> MoqFormatResult<u64> {
    if !b.bit(table)? {
        return Err(framing("dynamic QPACK reference"));
    }
    Ok(b.bits(index, bits)?)
}

fn resolve_static_index(
    c: &mut impl ByteCursor,
    field: FieldSpec,
    bits: u32,
    prefix: u64,
    resolved: ComputedSpec,
) -> MoqFormatResult<(&'static str, &'static str)> {
    let index = read_prefix_int(c, field, bits, prefix)?;
    let entry = usize::try_from(index)
        .ok()
        .and_then(|i| StaticReference::ENTRIES.get(i).copied())
        .ok_or_else(|| framing("invalid QPACK static index"))?;
    c.computed(resolved, || (SyntaxValue::UInt(index), None));
    Ok(entry)
}

#[derive(WireSchema)]
#[wire(name = "literal", spec = media_standards::RFC9204, syntax = "4.5.6")]
struct LiteralName {
    /// Set when the literal name uses the HPACK Huffman code.
    #[wire(domain = Flag, semantics = "4.1.2")]
    huffman: bool,
    /// Encoded name length in octets, starting with a three-bit integer prefix.
    #[wire(domain = Numeric, unit = "bytes")]
    length: u64,
}

#[derive(WireSchema)]
#[wire(name = "value_prefix", spec = media_standards::RFC9204, syntax = "4.5")]
struct ValuePrefix {
    /// Set when the literal value uses the HPACK Huffman code.
    #[wire(domain = Flag, syntax = "4.1.2")]
    huffman: bool,
    /// Encoded value length in octets, starting with a seven-bit integer prefix.
    #[wire(domain = Numeric, syntax = "4.1.2", unit = "bytes")]
    length: u64,
}

enum FieldSource {
    Indexed(StaticReference),
    NameReference(StaticNameReference),
    Literal(LiteralName),
}

#[derive(WireSchema)]
#[wire(name = "qpack_field_prefix", spec = media_standards::RFC9204, syntax = "4.5")]
#[wire_transient(
    indexed,
    domain = Flag,
    syntax = "4.5.2",
    doc = "A leading one selects an indexed field line."
)]
#[wire_transient(
    name_reference,
    domain = Flag,
    syntax = "4.5.4",
    doc = "A one after the leading zero selects a literal value with a referenced name."
)]
#[wire_transient(
    literal_name,
    domain = Flag,
    syntax = "4.5.6",
    doc = "A one after two leading zeros selects a literal name and value."
)]
struct FieldLine {
    /// A set N bit requires intermediaries to forward this field line as a literal.
    #[wire(domain = Flag, semantics = "4.5.4")]
    never_index: bool,
    #[wire(skip)]
    source: FieldSource,
}

impl FieldLine {
    fn read<C: ByteCursor>(cursor: &mut C) -> MoqFormatResult<Self> {
        let f = &Self::F;
        cursor.msb_fields::<1, _, _, MoqFormatError, _>(Self::SCHEMA.root, |b| {
            let (source, never_index) = if b.bit(f.indexed)? {
                let fields = &StaticReference::F;
                let index =
                    read_static_index(b, fields.static_table, fields.index, FIELD_INDEX_BITS)?;
                (FieldSource::Indexed(StaticReference { index }), false)
            } else if b.bit(f.name_reference)? {
                let never_index = b.bit(f.never_index)?;
                let fields = &StaticNameReference::F;
                let index =
                    read_static_index(b, fields.static_table, fields.index, NAME_INDEX_BITS)?;
                (
                    FieldSource::NameReference(StaticNameReference { index }),
                    never_index,
                )
            } else {
                if !b.bit(f.literal_name)? {
                    return Err(framing("QPACK post-base reference"));
                }
                let never_index = b.bit(f.never_index)?;
                let name = LiteralName {
                    huffman: b.bit(LiteralName::F.huffman)?,
                    length: b.bits(LiteralName::F.length, 3)?,
                };
                (FieldSource::Literal(name), never_index)
            };
            Ok(Self {
                source,
                never_index,
            })
        })
    }
}

fn decode_field<C: ByteCursor>(cursor: &mut C) -> MoqFormatResult<HeaderField> {
    let line = FieldLine::read(cursor)?;
    // This endpoint terminates the header block. It never inserts decoded
    // literals into a dynamic table or forwards them over a second connection.
    let _never_index = line.never_index;
    let name = match line.source {
        FieldSource::Indexed(reference) => {
            let f = &StaticReference::F;
            let (name, value) = resolve_static_index(
                cursor,
                f.index,
                FIELD_INDEX_BITS,
                reference.index,
                f.resolved_index,
            )?;
            return Ok(HeaderField::new(name, value));
        }
        FieldSource::NameReference(reference) => {
            let f = &StaticNameReference::F;
            let (name, _) = resolve_static_index(
                cursor,
                f.index,
                NAME_INDEX_BITS,
                reference.index,
                f.resolved_index,
            )?;
            name.to_owned()
        }
        FieldSource::Literal(name) => {
            let len = read_prefix_int(cursor, LiteralName::F.length, 3, name.length)?;
            read_qpack_string(cursor, HeaderField::F.name, name.huffman, len)?
        }
    };
    let f = &ValuePrefix::F;
    let prefix =
        cursor.msb_fields::<1, _, _, MoqFormatError, _>(ValuePrefix::SCHEMA.root, |b| {
            Ok(ValuePrefix {
                huffman: b.bit(f.huffman)?,
                length: b.bits(f.length, 7)?,
            })
        })?;
    let len = read_prefix_int(cursor, f.length, 7, prefix.length)?;
    let value = read_qpack_string(cursor, HeaderField::F.value, prefix.huffman, len)?;
    Ok(HeaderField { name, value })
}

pub(super) fn decode_field_section<C: ByteCursor>(
    cursor: &mut C,
) -> MoqFormatResult<Vec<HeaderField>> {
    cursor.scope(FieldSectionPrefix::SCHEMA.root, |c| {
        FieldSectionPrefix::read(c)?.validate()
    })?;
    let mut out = Vec::new();
    let mut size = 0;
    while cursor.has_remaining() {
        let field =
            cursor.scope_indexed(HeaderField::SCHEMA.root, out.len() as u32, decode_field)?;
        size = add_field(size, &field, MAX_FIELD_SECTION_SIZE)?;
        out.push(field);
    }
    Ok(out)
}

impl StaticReference {
    /// Complete RFC 9204 Appendix A QPACK Static Table (`0..=98`).
    const ENTRIES: &'static [(&'static str, &'static str)] = &[
        (":authority", ""),
        (":path", "/"),
        ("age", "0"),
        ("content-disposition", ""),
        ("content-length", "0"),
        ("cookie", ""),
        ("date", ""),
        ("etag", ""),
        ("if-modified-since", ""),
        ("if-none-match", ""),
        ("last-modified", ""),
        ("link", ""),
        ("location", ""),
        ("referer", ""),
        ("set-cookie", ""),
        (":method", "CONNECT"),
        (":method", "DELETE"),
        (":method", "GET"),
        (":method", "HEAD"),
        (":method", "OPTIONS"),
        (":method", "POST"),
        (":method", "PUT"),
        (":scheme", "http"),
        (":scheme", "https"),
        (":status", "103"),
        (":status", "200"),
        (":status", "304"),
        (":status", "404"),
        (":status", "503"),
        ("accept", "*/*"),
        ("accept", "application/dns-message"),
        ("accept-encoding", "gzip, deflate, br"),
        ("accept-ranges", "bytes"),
        ("access-control-allow-headers", "cache-control"),
        ("access-control-allow-headers", "content-type"),
        ("access-control-allow-origin", "*"),
        ("cache-control", "max-age=0"),
        ("cache-control", "max-age=2592000"),
        ("cache-control", "max-age=604800"),
        ("cache-control", "no-cache"),
        ("cache-control", "no-store"),
        ("cache-control", "public, max-age=31536000"),
        ("content-encoding", "br"),
        ("content-encoding", "gzip"),
        ("content-type", "application/dns-message"),
        ("content-type", "application/javascript"),
        ("content-type", "application/json"),
        ("content-type", "application/x-www-form-urlencoded"),
        ("content-type", "image/gif"),
        ("content-type", "image/jpeg"),
        ("content-type", "image/png"),
        ("content-type", "text/css"),
        ("content-type", "text/html; charset=utf-8"),
        ("content-type", "text/plain"),
        ("content-type", "text/plain;charset=utf-8"),
        ("range", "bytes=0-"),
        ("strict-transport-security", "max-age=31536000"),
        (
            "strict-transport-security",
            "max-age=31536000; includesubdomains",
        ),
        (
            "strict-transport-security",
            "max-age=31536000; includesubdomains; preload",
        ),
        ("vary", "accept-encoding"),
        ("vary", "origin"),
        ("x-content-type-options", "nosniff"),
        ("x-xss-protection", "1; mode=block"),
        (":status", "100"),
        (":status", "204"),
        (":status", "206"),
        (":status", "302"),
        (":status", "400"),
        (":status", "403"),
        (":status", "421"),
        (":status", "425"),
        (":status", "500"),
        ("accept-language", ""),
        ("access-control-allow-credentials", "FALSE"),
        ("access-control-allow-credentials", "TRUE"),
        ("access-control-allow-headers", "*"),
        ("access-control-allow-methods", "get"),
        ("access-control-allow-methods", "get, post, options"),
        ("access-control-allow-methods", "options"),
        ("access-control-expose-headers", "content-length"),
        ("access-control-request-headers", "content-type"),
        ("access-control-request-method", "get"),
        ("access-control-request-method", "post"),
        ("alt-svc", "clear"),
        ("authorization", ""),
        (
            "content-security-policy",
            "script-src 'none'; object-src 'none'; base-uri 'none'",
        ),
        ("early-data", "1"),
        ("expect-ct", ""),
        ("forwarded", ""),
        ("if-range", ""),
        ("origin", ""),
        ("purpose", "prefetch"),
        ("server", ""),
        ("timing-allow-origin", "*"),
        ("upgrade-insecure-requests", "1"),
        ("user-agent", ""),
        ("x-forwarded-for", ""),
        ("x-frame-options", "deny"),
        ("x-frame-options", "sameorigin"),
    ];
}

// Both index forms select the same Appendix A row. A literal field line
// borrows only its name, even when that row has a non-empty value.
const fn static_rows(include_value: bool) -> [ValueInfo; StaticReference::ENTRIES.len()] {
    let mut rows = [ValueInfo {
        key: ValueKey::Exact(0),
        label: "",
        summary: None,
        status: ValueStatus::Assigned,
        refs: &[],
    }; StaticReference::ENTRIES.len()];
    let mut i = 0;
    while i < rows.len() {
        let (name, value) = StaticReference::ENTRIES[i];
        rows[i].key = ValueKey::Exact(i as u64);
        rows[i].label = name;
        if include_value && !value.is_empty() {
            rows[i].summary = Some(value);
        }
        i += 1;
    }
    rows
}

impl InspectValues for StaticReference {
    const TABLE: &'static ValueTable = {
        static TABLE: ValueTable = ValueTable::new(
            "qpack.static_index",
            &[media_standards::RFC9204.reference(RefRole::ValueTable, Some("A"))],
            &static_rows(true),
        );
        &TABLE
    };
}

impl InspectValues for StaticNameReference {
    const TABLE: &'static ValueTable = {
        static TABLE: ValueTable = ValueTable::new(
            "qpack.static_name_index",
            StaticReference::TABLE.refs,
            &static_rows(false),
        );
        &TABLE
    };
}

/// RFC 7541 Appendix B canonical Huffman table `(code, bit_len)` for symbols `0..=256` (`256` = EOS).
const HUFFMAN_CODES: [(u32, u8); 257] = [
    (0x1ff8, 13),
    (0x7fffd8, 23),
    (0xfffffe2, 28),
    (0xfffffe3, 28),
    (0xfffffe4, 28),
    (0xfffffe5, 28),
    (0xfffffe6, 28),
    (0xfffffe7, 28),
    (0xfffffe8, 28),
    (0xffffea, 24),
    (0x3ffffffc, 30),
    (0xfffffe9, 28),
    (0xfffffea, 28),
    (0x3ffffffd, 30),
    (0xfffffeb, 28),
    (0xfffffec, 28),
    (0xfffffed, 28),
    (0xfffffee, 28),
    (0xfffffef, 28),
    (0xffffff0, 28),
    (0xffffff1, 28),
    (0xffffff2, 28),
    (0x3ffffffe, 30),
    (0xffffff3, 28),
    (0xffffff4, 28),
    (0xffffff5, 28),
    (0xffffff6, 28),
    (0xffffff7, 28),
    (0xffffff8, 28),
    (0xffffff9, 28),
    (0xffffffa, 28),
    (0xffffffb, 28),
    (0x14, 6),
    (0x3f8, 10),
    (0x3f9, 10),
    (0xffa, 12),
    (0x1ff9, 13),
    (0x15, 6),
    (0xf8, 8),
    (0x7fa, 11),
    (0x3fa, 10),
    (0x3fb, 10),
    (0xf9, 8),
    (0x7fb, 11),
    (0xfa, 8),
    (0x16, 6),
    (0x17, 6),
    (0x18, 6),
    (0x0, 5),
    (0x1, 5),
    (0x2, 5),
    (0x19, 6),
    (0x1a, 6),
    (0x1b, 6),
    (0x1c, 6),
    (0x1d, 6),
    (0x1e, 6),
    (0x1f, 6),
    (0x5c, 7),
    (0xfb, 8),
    (0x7ffc, 15),
    (0x20, 6),
    (0xffb, 12),
    (0x3fc, 10),
    (0x1ffa, 13),
    (0x21, 6),
    (0x5d, 7),
    (0x5e, 7),
    (0x5f, 7),
    (0x60, 7),
    (0x61, 7),
    (0x62, 7),
    (0x63, 7),
    (0x64, 7),
    (0x65, 7),
    (0x66, 7),
    (0x67, 7),
    (0x68, 7),
    (0x69, 7),
    (0x6a, 7),
    (0x6b, 7),
    (0x6c, 7),
    (0x6d, 7),
    (0x6e, 7),
    (0x6f, 7),
    (0x70, 7),
    (0x71, 7),
    (0x72, 7),
    (0xfc, 8),
    (0x73, 7),
    (0xfd, 8),
    (0x1ffb, 13),
    (0x7fff0, 19),
    (0x1ffc, 13),
    (0x3ffc, 14),
    (0x22, 6),
    (0x7ffd, 15),
    (0x3, 5),
    (0x23, 6),
    (0x4, 5),
    (0x24, 6),
    (0x5, 5),
    (0x25, 6),
    (0x26, 6),
    (0x27, 6),
    (0x6, 5),
    (0x74, 7),
    (0x75, 7),
    (0x28, 6),
    (0x29, 6),
    (0x2a, 6),
    (0x7, 5),
    (0x2b, 6),
    (0x76, 7),
    (0x2c, 6),
    (0x8, 5),
    (0x9, 5),
    (0x2d, 6),
    (0x77, 7),
    (0x78, 7),
    (0x79, 7),
    (0x7a, 7),
    (0x7b, 7),
    (0x7ffe, 15),
    (0x7fc, 11),
    (0x3ffd, 14),
    (0x1ffd, 13),
    (0xffffffc, 28),
    (0xfffe6, 20),
    (0x3fffd2, 22),
    (0xfffe7, 20),
    (0xfffe8, 20),
    (0x3fffd3, 22),
    (0x3fffd4, 22),
    (0x3fffd5, 22),
    (0x7fffd9, 23),
    (0x3fffd6, 22),
    (0x7fffda, 23),
    (0x7fffdb, 23),
    (0x7fffdc, 23),
    (0x7fffdd, 23),
    (0x7fffde, 23),
    (0xffffeb, 24),
    (0x7fffdf, 23),
    (0xffffec, 24),
    (0xffffed, 24),
    (0x3fffd7, 22),
    (0x7fffe0, 23),
    (0xffffee, 24),
    (0x7fffe1, 23),
    (0x7fffe2, 23),
    (0x7fffe3, 23),
    (0x7fffe4, 23),
    (0x1fffdc, 21),
    (0x3fffd8, 22),
    (0x7fffe5, 23),
    (0x3fffd9, 22),
    (0x7fffe6, 23),
    (0x7fffe7, 23),
    (0xffffef, 24),
    (0x3fffda, 22),
    (0x1fffdd, 21),
    (0xfffe9, 20),
    (0x3fffdb, 22),
    (0x3fffdc, 22),
    (0x7fffe8, 23),
    (0x7fffe9, 23),
    (0x1fffde, 21),
    (0x7fffea, 23),
    (0x3fffdd, 22),
    (0x3fffde, 22),
    (0xfffff0, 24),
    (0x1fffdf, 21),
    (0x3fffdf, 22),
    (0x7fffeb, 23),
    (0x7fffec, 23),
    (0x1fffe0, 21),
    (0x1fffe1, 21),
    (0x3fffe0, 22),
    (0x1fffe2, 21),
    (0x7fffed, 23),
    (0x3fffe1, 22),
    (0x7fffee, 23),
    (0x7fffef, 23),
    (0xfffea, 20),
    (0x3fffe2, 22),
    (0x3fffe3, 22),
    (0x3fffe4, 22),
    (0x7ffff0, 23),
    (0x3fffe5, 22),
    (0x3fffe6, 22),
    (0x7ffff1, 23),
    (0x3ffffe0, 26),
    (0x3ffffe1, 26),
    (0xfffeb, 20),
    (0x7fff1, 19),
    (0x3fffe7, 22),
    (0x7ffff2, 23),
    (0x3fffe8, 22),
    (0x1ffffec, 25),
    (0x3ffffe2, 26),
    (0x3ffffe3, 26),
    (0x3ffffe4, 26),
    (0x7ffffde, 27),
    (0x7ffffdf, 27),
    (0x3ffffe5, 26),
    (0xfffff1, 24),
    (0x1ffffed, 25),
    (0x7fff2, 19),
    (0x1fffe3, 21),
    (0x3ffffe6, 26),
    (0x7ffffe0, 27),
    (0x7ffffe1, 27),
    (0x3ffffe7, 26),
    (0x7ffffe2, 27),
    (0xfffff2, 24),
    (0x1fffe4, 21),
    (0x1fffe5, 21),
    (0x3ffffe8, 26),
    (0x3ffffe9, 26),
    (0xffffffd, 28),
    (0x7ffffe3, 27),
    (0x7ffffe4, 27),
    (0x7ffffe5, 27),
    (0xfffec, 20),
    (0xfffff3, 24),
    (0xfffed, 20),
    (0x1fffe6, 21),
    (0x3fffe9, 22),
    (0x1fffe7, 21),
    (0x1fffe8, 21),
    (0x7ffff3, 23),
    (0x3fffea, 22),
    (0x3fffeb, 22),
    (0x1ffffee, 25),
    (0x1ffffef, 25),
    (0xfffff4, 24),
    (0xfffff5, 24),
    (0x3ffffea, 26),
    (0x7ffff4, 23),
    (0x3ffffeb, 26),
    (0x7ffffe6, 27),
    (0x3ffffec, 26),
    (0x3ffffed, 26),
    (0x7ffffe7, 27),
    (0x7ffffe8, 27),
    (0x7ffffe9, 27),
    (0x7ffffea, 27),
    (0x7ffffeb, 27),
    (0xffffffe, 28),
    (0x7ffffec, 27),
    (0x7ffffed, 27),
    (0x7ffffee, 27),
    (0x7ffffef, 27),
    (0x7fffff0, 27),
    (0x3ffffee, 26),
    (0x3fffffff, 30), // EOS (256)
];

fn huffman_decode(input: &[u8]) -> MoqFormatResult<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 2);
    let mut acc: u64 = 0;
    let mut acc_bits: u8 = 0;

    for &byte in input {
        acc = (acc << 8) | u64::from(byte);
        acc_bits += 8;

        while acc_bits >= 5 {
            let mut matched = false;
            for (sym, &(code, clen)) in HUFFMAN_CODES.iter().enumerate() {
                if acc_bits >= clen {
                    let shift = acc_bits - clen;
                    let candidate = ((acc >> shift) & ((1u64 << clen) - 1)) as u32;
                    if candidate == code {
                        if sym == 256 {
                            return Err(MoqFormatError::WebTransportFraming(
                                "EOS symbol inside Huffman string".to_owned(),
                            ));
                        }
                        out.push(sym as u8);
                        acc_bits -= clen;
                        acc &= (1u64 << acc_bits) - 1;
                        matched = true;
                        break;
                    }
                }
            }
            if !matched {
                if acc_bits >= 30 {
                    return Err(MoqFormatError::WebTransportFraming(
                        "invalid Huffman code sequence".to_owned(),
                    ));
                }
                break;
            }
        }
    }

    if acc_bits > 7 {
        return Err(MoqFormatError::WebTransportFraming(
            "Huffman trailing bits > 7".to_owned(),
        ));
    }
    if acc_bits > 0 {
        let pad_mask = (1u64 << acc_bits) - 1;
        if (acc & pad_mask) != pad_mask {
            return Err(MoqFormatError::WebTransportFraming(
                "non-1s Huffman EOS padding".to_owned(),
            ));
        }
    }
    Ok(out)
}
