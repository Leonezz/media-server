//! Strongly-typed RFC 8216 / RFC 8216bis playlist data structures.

use std::borrow::Cow;

use wire_codec::{
    InspectLabel, InspectValues, StructSchema, TextCursor, TextInspect, ValueInfo, ValueTable,
    WireSchema,
};

use crate::errors::{HlsFormatError, HlsFormatResult};

/// Byte sub-range specification (`<length>[@<offset>]`) for a segment or initialization section.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "hls_byte_range", spec = media_standards::RFC8216, syntax = "4.3.2.2")]
pub struct ByteRange {
    /// Length of the sub-range in bytes.
    #[wire(domain = Numeric, unit = "bytes")]
    pub length: u64,
    /// Optional byte offset from the start of the resource.
    #[wire(
        domain = Numeric,
        unit = "bytes",
        note = "When omitted, starts immediately after the previous sub-range of the same resource in EXT-X-BYTERANGE/EXT-X-PART, or at byte 0 in EXT-X-MAP."
    )]
    pub offset: Option<u64>,
}

impl ByteRange {
    pub fn decode_from_cursor<'a, C: TextCursor<'a>>(
        c: &mut C,
        raw: &'a str,
    ) -> HlsFormatResult<Self> {
        if let Some((len_str, off_str)) = raw.split_once('@') {
            let length = crate::parser::uint(c, Self::F.length, len_str, "BYTERANGE.length")?;
            let offset = crate::parser::uint(c, Self::F.offset, off_str, "BYTERANGE.offset")?;
            Ok(Self {
                length,
                offset: Some(offset),
            })
        } else {
            let length = crate::parser::uint(c, Self::F.length, raw, "BYTERANGE.length")?;
            Ok(Self {
                length,
                offset: None,
            })
        }
    }

    pub fn parse(raw: &str) -> HlsFormatResult<Self> {
        <Self as TextInspect>::parse_text(raw)
    }
}

impl TextInspect for ByteRange {
    type Error = HlsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let raw = cursor.remaining_str().trim();
        Self::decode_from_cursor(cursor, raw)
    }
}

impl std::fmt::Display for ByteRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.offset {
            Some(offset) => write!(f, "{}@{}", self.length, offset),
            None => write!(f, "{}", self.length),
        }
    }
}

/// Decimal video resolution (`<width>x<height>`) for a Variant Stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "hls_resolution", spec = media_standards::RFC8216, syntax = "4.2", semantics = "4.3.4.2")]
pub struct Resolution {
    /// Horizontal pixel dimension.
    #[wire(domain = Numeric, unit = "px")]
    pub width: u32,
    /// Vertical pixel dimension.
    #[wire(domain = Numeric, unit = "px")]
    pub height: u32,
}

impl Resolution {
    pub fn decode_from_cursor<'a, C: TextCursor<'a>>(
        c: &mut C,
        raw: &'a str,
    ) -> HlsFormatResult<Self> {
        let Some((w, h)) = raw.split_once('x').or_else(|| raw.split_once('X')) else {
            c.try_map_str::<(), _, _>(Self::F.width, raw, |_| {
                Err(HlsFormatError::InvalidAttribute {
                    name: "RESOLUTION",
                    byte_offset: None,
                    detail: "expected WIDTHxHEIGHT",
                })
            })
            .map_err(|e| e.at_byte(c.byte_offset_of(raw)))?;
            unreachable!()
        };
        let width = crate::parser::uint(c, Self::F.width, w, "RESOLUTION.width")?;
        let height = crate::parser::uint(c, Self::F.height, h, "RESOLUTION.height")?;
        Ok(Self { width, height })
    }

    pub fn parse(raw: &str) -> HlsFormatResult<Self> {
        <Self as TextInspect>::parse_text(raw)
    }
}

impl TextInspect for Resolution {
    type Error = HlsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let raw = cursor.remaining_str().trim();
        Self::decode_from_cursor(cursor, raw)
    }
}

impl std::fmt::Display for Resolution {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "hls.playlist_type", spec = media_standards::RFC8216, clause = "4.3.3.5")]
pub enum PlaylistType {
    /// Append-only live event playlist; previously published segments must not be removed.
    #[inspect(value = "EVENT", label = "EVENT")]
    Event,
    /// Immutable video-on-demand playlist whose segments will not change.
    #[inspect(value = "VOD", label = "VOD")]
    Vod,
}

impl PlaylistType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Event => "EVENT",
            Self::Vod => "VOD",
        }
    }

    pub fn parse(raw: &str) -> HlsFormatResult<Self> {
        match raw.trim() {
            "EVENT" => Ok(Self::Event),
            "VOD" => Ok(Self::Vod),
            _ => Err(HlsFormatError::InvalidTag {
                tag: "#EXT-X-PLAYLIST-TYPE",
                detail: "expected EVENT or VOD",
                byte_offset: None,
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "hls.media_type", spec = media_standards::RFC8216, clause = "4.3.4.1")]
pub enum MediaType {
    /// Audio rendition group member.
    #[inspect(value = "AUDIO", label = "AUDIO")]
    Audio,
    /// Video rendition group member.
    #[inspect(value = "VIDEO", label = "VIDEO")]
    Video,
    /// Subtitle rendition group member.
    #[inspect(value = "SUBTITLES", label = "SUBTITLES")]
    Subtitles,
    /// Closed-caption rendition carried inside the video stream.
    #[inspect(value = "CLOSED-CAPTIONS", label = "CLOSED-CAPTIONS")]
    ClosedCaptions,
}

impl MediaType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Audio => "AUDIO",
            Self::Video => "VIDEO",
            Self::Subtitles => "SUBTITLES",
            Self::ClosedCaptions => "CLOSED-CAPTIONS",
        }
    }

    pub fn parse(raw: &str) -> HlsFormatResult<Self> {
        match raw {
            "AUDIO" => Ok(Self::Audio),
            "VIDEO" => Ok(Self::Video),
            "SUBTITLES" => Ok(Self::Subtitles),
            "CLOSED-CAPTIONS" => Ok(Self::ClosedCaptions),
            _ => Err(HlsFormatError::InvalidAttribute {
                name: "TYPE",
                byte_offset: None,
                detail: "unknown EXT-X-MEDIA TYPE",
            }),
        }
    }
}

/// Encryption method token carried by EXT-X-KEY and EXT-X-SESSION-KEY METHOD.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyMethod {
    None,
    Aes128,
    SampleAes,
    SampleAesCtr,
    Other(String),
}

// The draft assigns AES-256-GCM even though it travels through Other.
// Describing a wire token must not change the client's method selection.
wire_codec::value_table! {
    KeyMethodValues, "hls.key_method", media_standards::HLS_2ND_22, "4.4.4.4",
    [
        (Text(KeyMethod::Aes128.as_str()), Assigned, "AES-128", "Whole segments use AES-128 in CBC mode with PKCS#7 padding."),
        (Text("AES-256-GCM"), Assigned, "AES-256-GCM", "Whole segments use AES-256 in GCM mode with an in-segment IV and authentication tag."),
        (Text(KeyMethod::None.as_str()), Assigned, "NONE", "Subsequent media segments are unencrypted."),
        (Text(KeyMethod::SampleAes.as_str()), Assigned, "SAMPLE-AES", "Encryption applies to media samples, using the cbcs scheme for fMP4."),
        (Text(KeyMethod::SampleAesCtr.as_str()), Assigned, "SAMPLE-AES-CTR", "Encryption applies to fMP4 media samples using the cenc scheme."),
    ]
}

impl InspectValues for KeyMethod {
    const TABLE: &'static ValueTable = KeyMethodValues::TABLE;
}

impl InspectLabel for KeyMethod {
    fn value_info(&self) -> Option<&'static ValueInfo> {
        Self::TABLE.lookup_text(self.as_str())
    }

    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(Cow::Borrowed(
            self.value_info().map_or("Other", |entry| entry.label),
        ))
    }
}

impl KeyMethod {
    pub const fn as_str(&self) -> &str {
        match self {
            Self::None => "NONE",
            Self::Aes128 => "AES-128",
            Self::SampleAes => "SAMPLE-AES",
            Self::SampleAesCtr => "SAMPLE-AES-CTR",
            Self::Other(s) => s.as_str(),
        }
    }

    pub fn parse(raw: &str) -> HlsFormatResult<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed
                .bytes()
                .any(|b| !b.is_ascii_uppercase() && !b.is_ascii_digit() && b != b'-')
        {
            return Err(HlsFormatError::InvalidAttribute {
                name: "METHOD",
                detail: "invalid EXT-X-KEY METHOD token",
                byte_offset: None,
            });
        }
        Ok(match trimmed {
            "NONE" => Self::None,
            "AES-128" => Self::Aes128,
            "SAMPLE-AES" => Self::SampleAes,
            "SAMPLE-AES-CTR" => Self::SampleAesCtr,
            other => Self::Other(other.to_owned()),
        })
    }
}

/// Parse an RFC 8216 128-bit hexadecimal sequence (`0x...` or `0X...`) left-padded to 16 bytes.
pub fn parse_hex_iv_128(raw: &str) -> HlsFormatResult<[u8; 16]> {
    let hex = raw
        .strip_prefix("0x")
        .or_else(|| raw.strip_prefix("0X"))
        .ok_or(HlsFormatError::InvalidAttribute {
            name: "IV",
            detail: "expected 0x-prefixed hexadecimal sequence",
            byte_offset: None,
        })?;
    if hex.is_empty() || hex.len() > 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(HlsFormatError::InvalidAttribute {
            name: "IV",
            detail: "expected 1 to 32 hexadecimal digits after 0x",
            byte_offset: None,
        });
    }
    let mut padded = [b'0'; 32];
    padded[32 - hex.len()..].copy_from_slice(hex.as_bytes());
    let mut out = [0u8; 16];
    for (i, dst) in out.iter_mut().enumerate() {
        let hi = hex_nibble(padded[i * 2]);
        let lo = hex_nibble(padded[i * 2 + 1]);
        *dst = (hi << 4) | lo;
    }
    Ok(out)
}

/// Format a 128-bit IV as lowercase `0x` + 32 hex digits.
pub fn format_hex_iv_128(iv: &[u8; 16]) -> String {
    let mut out = String::with_capacity(34);
    out.push_str("0x");
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for &b in iv {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

pub(crate) fn validate_hex_sequence(name: &'static str, raw: &str) -> HlsFormatResult<()> {
    let hex = raw
        .strip_prefix("0x")
        .or_else(|| raw.strip_prefix("0X"))
        .ok_or(HlsFormatError::InvalidAttribute {
            name,
            detail: "expected 0x-prefixed hexadecimal sequence",
            byte_offset: None,
        })?;
    if hex.is_empty() || hex.len() % 2 != 0 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(HlsFormatError::InvalidAttribute {
            name,
            detail: "expected non-empty even-length hexadecimal digits after 0x",
            byte_offset: None,
        });
    }
    Ok(())
}

fn hex_nibble(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => unreachable!("validated hex digit"),
    }
}

// The attribute cursor retains the complete quoted-string token for KEYFORMAT.
wire_codec::value_table! {
    KeyFormat, "hls.key_format", media_standards::RFC8216, "5.1",
    [
        (Text("\"identity\""), Assigned, "identity", "The key resource contains the binary key itself."),
    ]
}

/// Encryption key declaration carried by EXT-X-KEY or EXT-X-SESSION-KEY.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "hls_encryption_key",
    spec = media_standards::RFC8216,
    syntax = "4.3.2.4",
    semantics = "4.3.2.4"
)]
#[wire_transient(
    unknown_attribute,
    domain = Opaque,
    constraint = "6.3.1",
    doc = "Unrecognized EXT-X-KEY or EXT-X-SESSION-KEY attribute preserved verbatim.",
    note = "Clients ignore unrecognized attribute names."
)]
pub struct EncryptionKey {
    /// Encryption method applied to subsequent media segments (METHOD).
    #[wire(values = KeyMethod)]
    pub method: KeyMethod,
    /// Quoted URI identifying the key resource (URI), required unless METHOD is NONE.
    #[wire(domain = Text)]
    pub uri: Option<String>,
    /// Optional 128-bit initialization vector represented as a 0x-prefixed hex sequence (IV).
    #[wire(domain = Bytes)]
    pub iv: Option<[u8; 16]>,
    /// Optional quoted string specifying how the key is represented in the resource identified by URI (KEYFORMAT).
    #[wire(values = KeyFormat, note = "An omitted KEYFORMAT denotes identity.")]
    pub keyformat: Option<String>,
    /// Slash-separated versions of the representation selected by KEYFORMAT (KEYFORMATVERSIONS).
    #[wire(domain = Contextual)]
    pub keyformat_versions: Option<String>,
}

/// Timed metadata range declared by EXT-X-DATERANGE.
#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(
    name = "hls_date_range",
    spec = media_standards::RFC8216,
    syntax = "4.3.2.7",
    semantics = "4.3.2.7"
)]
#[wire_transient(
    client_attribute,
    domain = Opaque,
    doc = "Verbatim value token of a user-defined X-prefixed EXT-X-DATERANGE attribute."
)]
#[wire_transient(
    unknown_attribute,
    domain = Opaque,
    constraint = "6.3.1",
    doc = "Unrecognized EXT-X-DATERANGE attribute preserved verbatim.",
    note = "Clients ignore unrecognized attribute names."
)]
pub struct DateRange {
    /// Required quoted identifier uniquely naming this date range in the playlist (ID).
    #[wire(domain = Identifier)]
    pub id: String,
    /// Optional client-defined quoted class label grouping related date ranges (CLASS).
    #[wire(domain = Identifier)]
    pub class: Option<String>,
    /// Required quoted ISO 8601 date-time marking the start of the date range (START-DATE).
    #[wire(domain = Numeric)]
    pub start_date: String,
    /// Optional quoted ISO 8601 date-time marking the end of the date range (END-DATE).
    #[wire(domain = Numeric)]
    pub end_date: Option<String>,
    /// Optional duration of the date range in seconds (DURATION).
    #[wire(domain = Numeric, unit = "s")]
    pub duration: Option<f64>,
    /// Optional expected duration of the date range in seconds (PLANNED-DURATION).
    #[wire(domain = Numeric, unit = "s")]
    pub planned_duration: Option<f64>,
    /// Optional hexadecimal SCTE-35 splice info section command payload (SCTE35-CMD).
    #[wire(domain = Opaque)]
    pub scte35_cmd: Option<String>,
    /// Optional hexadecimal SCTE-35 splice-out command payload (SCTE35-OUT).
    #[wire(domain = Opaque)]
    pub scte35_out: Option<String>,
    /// Optional hexadecimal SCTE-35 splice-in command payload (SCTE35-IN).
    #[wire(domain = Opaque)]
    pub scte35_in: Option<String>,
    /// END-ON-NEXT=YES sets the end to the earliest later start date of a range in the same CLASS.
    #[wire(domain = Flag, note = "Only YES is defined when present. Omission gives no such end-time rule.")]
    pub end_on_next: bool,
    /// Additional X-prefixed client attributes preserved in order.
    #[wire(skip)]
    pub client_attributes: Vec<(String, String)>,
}

/// Alternative Media Rendition declared by an EXT-X-MEDIA tag.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "hls_media_rendition",
    spec = media_standards::RFC8216,
    syntax = "4.3.4.1",
    semantics = "4.3.4.1"
)]
#[wire_transient(
    unknown_attribute,
    domain = Opaque,
    constraint = "6.3.1",
    doc = "Unrecognized EXT-X-MEDIA attribute preserved verbatim.",
    note = "Clients ignore unrecognized attribute names."
)]
pub struct MediaRendition {
    /// Rendition media type (TYPE attribute).
    #[wire(values = MediaType, note = "Required.")]
    pub media_type: MediaType,
    /// Identifier of the rendition group this member belongs to (GROUP-ID).
    #[wire(domain = Identifier, note = "Required non-empty quoted-string.")]
    pub group_id: String,
    /// Human-readable description of the rendition (NAME).
    #[wire(domain = Text, note = "Required non-empty quoted-string; unique within its GROUP-ID and LANGUAGE.")]
    pub name: String,
    /// Primary language of the rendition as an RFC 5646 tag (LANGUAGE).
    #[wire(domain = Text, note = "Optional quoted-string.")]
    pub language: Option<String>,
    /// Whether clients should play this rendition absent an explicit user choice (DEFAULT).
    #[wire(domain = Flag, note = "Optional YES/NO enumerated-string; defaults to NO.")]
    pub default: bool,
    /// Whether clients may select this rendition automatically to match playback environment (AUTOSELECT).
    #[wire(
        domain = Flag,
        note = "Optional YES/NO enumerated-string; defaults to NO and must be YES when DEFAULT=YES."
    )]
    pub autoselect: bool,
    /// Indicates whether the rendition contains forced subtitles (FORCED).
    #[wire(
        domain = Flag,
        note = "Optional YES/NO enumerated-string; defaults to NO and applies only to SUBTITLES."
    )]
    pub forced: bool,
    /// Optional quoted comma-separated list of Uniform Type Identifiers describing rendition characteristics (CHARACTERISTICS).
    #[wire(domain = Text)]
    pub characteristics: Option<String>,
    /// Maximum independent audio channel count followed by optional codec-specific parameters (CHANNELS).
    #[wire(
        domain = Contextual,
        reference(spec = media_standards::HLS_2ND_22, role = semantics, clause = "4.4.6.1"),
        note = "First parameter is a positive decimal channel count; optional codec-specific suffixes such as /JOC follow HLS 2nd Edition."
    )]
    pub channels: Option<String>,
    /// URI of the Media Playlist for this rendition (URI).
    #[wire(
        domain = Text,
        note = "Optional quoted-string; required for SUBTITLES and forbidden for CLOSED-CAPTIONS."
    )]
    pub uri: Option<String>,
}

/// Variant Stream declared by an EXT-X-STREAM-INF tag and its following Media Playlist URI.
#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(
    name = "hls_variant_stream",
    spec = media_standards::RFC8216,
    syntax = "4.3.4.2",
    semantics = "4.3.4.2"
)]
#[wire_transient(
    unknown_attribute,
    domain = Opaque,
    constraint = "6.3.1",
    doc = "Unrecognized EXT-X-STREAM-INF attribute preserved verbatim.",
    note = "Clients ignore unrecognized attribute names."
)]
pub struct VariantStream {
    /// Peak segment bit rate of the Variant Stream (BANDWIDTH).
    #[wire(
        domain = Numeric,
        unit = "bps",
        note = "Required decimal-integer upper bound including container overhead."
    )]
    pub bandwidth: u64,
    /// Average segment bit rate of the Variant Stream (AVERAGE-BANDWIDTH).
    #[wire(domain = Numeric, unit = "bps", note = "Optional decimal-integer average bit rate.")]
    pub average_bandwidth: Option<u64>,
    /// Comma-separated list of media format strings present in the Variant Stream (CODECS).
    #[wire(
        domain = Text,
        reference(spec = media_standards::RFC6381, role = syntax),
        note = "Optional quoted-string; recommended on every EXT-X-STREAM-INF."
    )]
    pub codecs: Option<String>,
    /// Optimal pixel resolution for displaying all video in the Variant Stream (RESOLUTION).
    #[wire(domain = Structure, note = "Optional decimal-resolution (WIDTHxHEIGHT).")]
    pub resolution: Option<Resolution>,
    /// Maximum frame rate for all video in the Variant Stream (FRAME-RATE).
    #[wire(domain = Numeric, unit = "fps", note = "Optional positive decimal-floating-point value.")]
    pub frame_rate: Option<f64>,
    /// GROUP-ID of an EXT-X-MEDIA TYPE=AUDIO group associated with this variant (AUDIO).
    #[wire(domain = Identifier, note = "Optional quoted-string matching an EXT-X-MEDIA GROUP-ID.")]
    pub audio: Option<String>,
    /// GROUP-ID of an EXT-X-MEDIA TYPE=SUBTITLES group associated with this variant (SUBTITLES).
    #[wire(domain = Identifier, note = "Optional quoted-string matching an EXT-X-MEDIA GROUP-ID.")]
    pub subtitles: Option<String>,
    /// URI of the Media Playlist carrying this Variant Stream.
    #[wire(domain = Text, note = "Required URI line immediately following EXT-X-STREAM-INF.")]
    pub uri: String,
}

/// Low-Latency HLS server capabilities and hold-back directives declared by EXT-X-SERVER-CONTROL.
#[derive(Debug, Clone, Copy, Default, PartialEq, WireSchema)]
#[wire(
    name = "hls_server_control",
    spec = media_standards::HLS_2ND_22,
    syntax = "4.4.3.8",
    semantics = "4.4.3.8"
)]
#[wire_transient(
    unknown_attribute,
    domain = Opaque,
    constraint = "6.3.1",
    doc = "Unrecognized EXT-X-SERVER-CONTROL attribute preserved verbatim.",
    note = "Clients ignore a tag with an unknown REQ- attribute and ignore other unknown attributes individually."
)]
pub struct ServerControl {
    /// Indicates the server supports blocking Media Playlist reload requests via _HLS_msn/_HLS_part (CAN-BLOCK-RELOAD).
    #[wire(domain = Flag, note = "Optional YES/NO; defaults to NO.")]
    pub can_block_reload: bool,
    /// Minimum distance from the live edge at which clients should start Low-Latency playback (PART-HOLD-BACK).
    #[wire(
        domain = Numeric,
        unit = "s",
        constraint = "4.4.3.8",
        note = "Required when EXT-X-PART-INF is present; must be at least 2 * PART-TARGET and should be at least 3 * PART-TARGET."
    )]
    pub part_hold_back: Option<f64>,
    /// Minimum distance from the live edge at which clients should start standard playback (HOLD-BACK).
    #[wire(
        domain = Numeric,
        unit = "s",
        constraint = "4.4.3.8",
        note = "Must be at least 3 * EXT-X-TARGETDURATION; defaults to 3 * EXT-X-TARGETDURATION when omitted."
    )]
    pub hold_back: Option<f64>,
    /// Skip boundary enabling Playlist Delta Updates via _HLS_skip (CAN-SKIP-UNTIL).
    #[wire(
        domain = Numeric,
        unit = "s",
        constraint = "4.4.3.8",
        note = "Must be at least 6 * EXT-X-TARGETDURATION."
    )]
    pub can_skip_until: Option<f64>,
}

/// Partial Segment metadata declared by EXT-X-PART-INF.
#[derive(Debug, Clone, Copy, PartialEq, WireSchema)]
#[wire(
    name = "hls_part_inf",
    spec = media_standards::HLS_2ND_22,
    syntax = "4.4.3.7",
    semantics = "4.4.3.7"
)]
#[wire_transient(
    unknown_attribute,
    domain = Opaque,
    constraint = "6.3.1",
    doc = "Unrecognized EXT-X-PART-INF attribute preserved verbatim.",
    note = "Clients ignore a tag with an unknown REQ- attribute and ignore other unknown attributes individually."
)]
pub struct PartInf {
    /// Maximum duration of any Partial Segment in the Media Playlist (PART-TARGET).
    #[wire(
        domain = Numeric,
        unit = "s",
        constraint = "4.4.3.7",
        note = "Required positive decimal-floating-point duration; required whenever EXT-X-PART appears."
    )]
    pub part_target: f64,
}

/// Media Initialization Section declared by EXT-X-MAP.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "hls_init_map",
    spec = media_standards::RFC8216,
    syntax = "4.3.2.5",
    semantics = "4.3.2.5"
)]
#[wire_transient(
    unknown_attribute,
    domain = Opaque,
    constraint = "6.3.1",
    doc = "Unrecognized EXT-X-MAP attribute preserved verbatim.",
    note = "Clients ignore unrecognized attribute names."
)]
pub struct InitMap {
    /// URI of the resource containing the Media Initialization Section (URI).
    #[wire(domain = Text, note = "Required non-empty quoted-string.")]
    pub uri: String,
    /// Optional byte sub-range within the initialization resource (BYTERANGE).
    #[wire(domain = Structure, note = "Quoted n[@o]; omitted offset defaults to byte 0 of the resource.")]
    pub byte_range: Option<ByteRange>,
}

/// Low-Latency HLS Partial Segment declared by EXT-X-PART.
#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(
    name = "hls_partial_segment",
    spec = media_standards::HLS_2ND_22,
    syntax = "4.4.4.9",
    semantics = "4.4.4.9"
)]
#[wire_transient(
    unknown_attribute,
    domain = Opaque,
    constraint = "6.3.1",
    doc = "Unrecognized EXT-X-PART attribute preserved verbatim.",
    note = "Clients ignore a tag with an unknown REQ- attribute and ignore other unknown attributes individually."
)]
pub struct PartialSegment {
    /// URI of the Partial Segment resource (URI).
    #[wire(domain = Text, note = "Required non-empty quoted-string.")]
    pub uri: String,
    /// Duration of the Partial Segment (DURATION).
    #[wire(
        domain = Numeric,
        unit = "s",
        note = "Required non-negative decimal-floating-point duration bounded by PART-TARGET."
    )]
    pub duration: f64,
    /// Whether the Partial Segment contains an independent frame (INDEPENDENT).
    #[wire(domain = Flag, note = "Optional YES/NO; defaults to NO.")]
    pub independent: bool,
    /// Optional byte sub-range within the Partial Segment resource (BYTERANGE).
    #[wire(
        domain = Structure,
        note = "Quoted n[@o]; omitted offset follows the previous Partial Segment of the same URI."
    )]
    pub byte_range: Option<ByteRange>,
    /// Whether the Partial Segment is unavailable and must not be loaded (GAP).
    #[wire(domain = Flag, note = "Optional YES/NO; defaults to NO.")]
    pub gap: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "hls.preload_hint_type", spec = media_standards::HLS_2ND_22, clause = "4.4.5.3")]
pub enum PreloadHintType {
    /// Upcoming Partial Segment resource.
    #[inspect(value = "PART", label = "PART")]
    Part,
    /// Upcoming Media Initialization Section resource.
    #[inspect(value = "MAP", label = "MAP")]
    Map,
}

impl PreloadHintType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Part => "PART",
            Self::Map => "MAP",
        }
    }

    pub fn parse(raw: &str) -> HlsFormatResult<Self> {
        match raw {
            "PART" => Ok(Self::Part),
            "MAP" => Ok(Self::Map),
            _ => Err(HlsFormatError::InvalidAttribute {
                name: "TYPE",
                byte_offset: None,
                detail: "unknown PRELOAD-HINT TYPE",
            }),
        }
    }
}

/// Low-Latency HLS preload hint declared by EXT-X-PRELOAD-HINT.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "hls_preload_hint",
    spec = media_standards::HLS_2ND_22,
    syntax = "4.4.5.3",
    semantics = "4.4.5.3"
)]
#[wire_transient(
    unknown_attribute,
    domain = Opaque,
    constraint = "6.3.1",
    doc = "Unrecognized EXT-X-PRELOAD-HINT attribute preserved verbatim.",
    note = "Clients ignore a tag with an unknown REQ- attribute and ignore other unknown attributes individually."
)]
pub struct PreloadHint {
    /// Kind of hinted resource (TYPE).
    #[wire(values = PreloadHintType, note = "Required PART or MAP.")]
    pub hint_type: PreloadHintType,
    /// URI of the hinted resource (URI).
    #[wire(domain = Text, note = "Required non-empty quoted-string.")]
    pub uri: String,
    /// Starting byte offset of the hinted resource (BYTERANGE-START).
    #[wire(
        domain = Numeric,
        unit = "bytes",
        note = "Optional non-negative decimal integer; defaults to 0 when omitted."
    )]
    pub byte_range_start: Option<u64>,
    /// Length of the hinted resource in bytes (BYTERANGE-LENGTH).
    #[wire(
        domain = Numeric,
        unit = "bytes",
        note = "Optional non-negative decimal integer; omitted means to end of resource."
    )]
    pub byte_range_length: Option<u64>,
}

/// Status report for an alternative Media Playlist declared by EXT-X-RENDITION-REPORT.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "hls_rendition_report",
    spec = media_standards::HLS_2ND_22,
    syntax = "4.4.5.4",
    semantics = "4.4.5.4"
)]
#[wire_transient(
    unknown_attribute,
    domain = Opaque,
    constraint = "6.3.1",
    doc = "Unrecognized EXT-X-RENDITION-REPORT attribute preserved verbatim.",
    note = "Clients ignore a tag with an unknown REQ- attribute and ignore other unknown attributes individually."
)]
pub struct RenditionReport {
    /// Relative URI of the reported Media Playlist (URI).
    #[wire(domain = Text, note = "Required non-empty quoted-string.")]
    pub uri: String,
    /// Media Sequence Number of the last Media Segment in the reported playlist (LAST-MSN).
    #[wire(
        domain = Numeric,
        note = "Optional decimal integer; required when the reported playlist contains media segments."
    )]
    pub last_msn: Option<u64>,
    /// Zero-based index of the last Partial Segment of LAST-MSN in the reported playlist (LAST-PART).
    #[wire(domain = Numeric, note = "Optional decimal integer; required when LAST-MSN has partial segments.")]
    pub last_part: Option<u32>,
}

/// Playlist Delta Update omission summary declared by EXT-X-SKIP.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "hls_skip_info",
    spec = media_standards::HLS_2ND_22,
    syntax = "4.4.5.2",
    semantics = "4.4.5.2"
)]
#[wire_transient(
    unknown_attribute,
    domain = Opaque,
    constraint = "6.3.1",
    doc = "Unrecognized EXT-X-SKIP attribute preserved verbatim.",
    note = "Clients ignore a tag with an unknown REQ- attribute and ignore other unknown attributes individually."
)]
pub struct SkipInfo {
    /// Number of Media Segments replaced by this EXT-X-SKIP tag (SKIPPED-SEGMENTS).
    #[wire(
        domain = Numeric,
        unit = "segments",
        note = "Required non-negative integer; advances the Media Sequence Number of the first listed segment."
    )]
    pub skipped_segments: u64,
    /// Tab-delimited list of EXT-X-DATERANGE IDs removed since the previous playlist (RECENTLY-REMOVED-DATERANGES).
    #[wire(domain = Text, note = "Optional quoted-string; required when delta updates skip date ranges.")]
    pub recently_removed_dateranges: Option<String>,
}

/// Completed Media Segment entry combining EXTINF, its URI, and applicable segment tags.
#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(
    name = "hls_media_segment",
    spec = media_standards::HLS_2ND_22,
    semantics = "4.4.4",
    reference(spec = media_standards::RFC8216, role = informative, clause = "4.3.2")
)]
pub struct MediaSegment {
    /// Derived Media Sequence Number of this segment.
    #[wire(
        domain = Numeric,
        spec = media_standards::RFC8216,
        semantics = "4.3.3.2",
        reference(spec = media_standards::HLS_2ND_22, role = semantics, clause = "4.4.5.2"),
        note = "Derived as media_sequence + skipped_segments + segment_index; not directly serialized."
    )]
    pub sequence: u64,
    /// Media Segment duration from the EXTINF tag.
    #[wire(
        domain = Numeric,
        unit = "s",
        spec = media_standards::RFC8216,
        syntax = "4.3.2.1",
        note = "Required non-negative decimal duration; rounded value must not exceed EXT-X-TARGETDURATION."
    )]
    pub duration: f64,
    /// Optional human-readable title following the comma in EXTINF.
    #[wire(domain = Text, spec = media_standards::RFC8216, syntax = "4.3.2.1")]
    pub title: Option<String>,
    /// URI of the Media Segment resource.
    #[wire(
        domain = Text,
        spec = media_standards::RFC8216,
        syntax = "4.1",
        semantics = "4.3.2.1",
        note = "Required URI line closing the EXTINF segment record."
    )]
    pub uri: String,
    /// Byte sub-range of the segment resource declared by EXT-X-BYTERANGE.
    #[wire(domain = Structure, spec = media_standards::RFC8216, syntax = "4.3.2.2")]
    pub byte_range: Option<ByteRange>,
    /// Indicates an encoding or timeline discontinuity before this segment (EXT-X-DISCONTINUITY).
    #[wire(
        domain = Flag,
        spec = media_standards::RFC8216,
        syntax = "4.3.2.3",
        note = "Defaults to false when EXT-X-DISCONTINUITY is absent."
    )]
    pub discontinuity: bool,
    /// Indicates the segment contains no media data and must not be loaded (EXT-X-GAP).
    #[wire(
        domain = Flag,
        spec = media_standards::HLS_2ND_22,
        syntax = "4.4.4.7",
        note = "HLS 2nd Edition tag; defaults to false when omitted."
    )]
    pub gap: bool,
    /// ISO 8601 date-time associated with the first sample of this segment (EXT-X-PROGRAM-DATE-TIME).
    #[wire(domain = Numeric, spec = media_standards::RFC8216, syntax = "4.3.2.6")]
    pub program_date_time: Option<String>,
    /// Media Initialization Section applying to this segment (EXT-X-MAP).
    #[wire(domain = Structure, spec = media_standards::RFC8216, syntax = "4.3.2.5")]
    pub init_map: Option<InitMap>,
    /// Encryption keys applying to this completed segment (EXT-X-KEY).
    #[wire(domain = Structure, rename = "key", spec = media_standards::RFC8216, syntax = "4.3.2.4")]
    pub keys: Vec<EncryptionKey>,
    /// Low-Latency HLS Partial Segments belonging to this completed segment (EXT-X-PART).
    #[wire(
        domain = Structure,
        rename = "partial_segment",
        spec = media_standards::HLS_2ND_22,
        syntax = "4.4.4.9"
    )]
    pub parts: Vec<PartialSegment>,
}
