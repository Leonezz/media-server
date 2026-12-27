//! Shared AVC, HEVC and VVC NAL framing and supplemental enhancement information.

pub mod annexb;
mod user_data;
pub mod vui;

use std::{borrow::Cow, ops::Range};

use wire_codec::{
    BitCursor, BitRead, BitSpan, ByteCursor, ByteReader, DEFAULT_MAX_WIRE_FRAME_LEN, FieldSpec,
    InspectBitReader, InspectLabel, RbspBitCursor, SyntaxTree, SyntaxValue, WireCodecError,
    WireCodecResult, WireSchema, inspect::OwnedRbspBitReader, inspect_rbsp,
};

/// ITU-T H.264 §7.3.1 and H.265 §7.3.1.1 share the first NAL header bit.
pub const fn forbidden_zero_bit(first: u8) -> bool {
    first & 0x80 != 0
}

/// The active H.264 or H.265 SPS can signal the sample range without
/// supplying a colour description. Absence of the signal is distinct from
/// explicit limited range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoSignal {
    pub full_range: bool,
    pub colour: Option<ColourDescription>,
}

/// Raw H.273 values. Preserve unspecified and reserved codes for inspection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColourDescription {
    pub primaries: u8,
    pub transfer: u8,
    pub matrix: u8,
}

/// A length-prefixed NAL unit or the first framing error in an AVC/HEVC sample.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LengthPrefixedNalu {
    /// Complete NAL bytes, excluding the length prefix.
    Complete(Range<usize>),
    /// Zero length, including the exact range of the offending prefix.
    Empty(Range<usize>),
    /// Available NAL bytes, possibly empty if only the length was received.
    Truncated {
        prefix: Range<usize>,
        declared: usize,
        available: Range<usize>,
    },
    /// Remaining bytes of an incomplete length prefix.
    TruncatedPrefix(Range<usize>),
    /// The configured length width is outside 1..=4 bytes.
    InvalidWidth(u8),
}

/// Walk a sample without copying. Only a known boundary permits recovery.
pub fn length_prefixed_nalus(data: &[u8], width: u8) -> impl Iterator<Item = LengthPrefixedNalu> {
    let mut cursor = Some(ByteReader::from_slice(data));
    std::iter::from_fn(move || {
        let mut reader = cursor.take()?;
        if !matches!(width, 1..=4) {
            return Some(LengthPrefixedNalu::InvalidWidth(width));
        }
        if reader.is_empty() {
            return None;
        }
        let prefix = data.len() - reader.remaining();
        let length = wire_codec::nalu::read_nalu_length(&mut reader, width);
        let start = data.len() - reader.remaining();
        let unit = match length {
            Err(_) if prefix == start => {
                return Some(LengthPrefixedNalu::TruncatedPrefix(prefix..data.len()));
            }
            Err(_) => LengthPrefixedNalu::Empty(prefix..start),
            Ok(len) if reader.advance(len).is_err() => {
                return Some(LengthPrefixedNalu::Truncated {
                    prefix: prefix..start,
                    declared: len,
                    available: start..data.len(),
                });
            }
            Ok(len) => LengthPrefixedNalu::Complete(start..start + len),
        };
        cursor = Some(reader);
        Some(unit)
    })
}

/// Bit reader used by codec-specific SEI syntax. During payload inspection
/// its visible input ends at the declared payload boundary.
pub type SeiReader<'a> = InspectBitReader<OwnedRbspBitReader<&'a [u8]>>;
type Bits<'a> = SeiReader<'a>;

#[derive(WireSchema)]
#[wire(
    name = "aud_rbsp",
    doc = "Access unit delimiter RBSP shared carrier for AVC and HEVC.",
    spec = media_standards::H264_V15,
    syntax = "7.3.2.4",
    semantics = "7.4.2.4",
    reference(spec = media_standards::H265_V10, clause = "7.3.2.5", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "7.4.3.5", role = semantics)
)]
#[wire_transient(
    primary_pic_type,
    direct_only,
    doc = "Slice types permitted in the primary coded picture of this AVC access unit.",
    note = "3-bit code 0..=7 per AVC Table 7-5 (I, P, B, SI, and SP combinations).",
    spec = media_standards::H264_V15,
    syntax = "7.3.2.4",
    semantics = "7.4.2.4",
    table = "Table 7-5"
)]
#[wire_transient(
    pic_type,
    direct_only,
    doc = "Slice types permitted in the coded pictures of this HEVC access unit.",
    note = "3-bit code 0..=2 (I; P/I; B/P/I); values 3..=7 are reserved in HEVC Table 7-2.",
    spec = media_standards::H265_V10,
    syntax = "7.3.2.5",
    semantics = "7.4.3.5",
    table = "Table 7-2",
    constraint = "7.4.3.5"
)]
struct Aud;

#[derive(WireSchema)]
#[wire(
    name = "sei_rbsp",
    doc = "Supplemental enhancement information RBSP containing one or more SEI messages.",
    spec = media_standards::H264_V15,
    syntax = "7.3.2.3",
    semantics = "7.4.2.3",
    reference(spec = media_standards::H265_V10, clause = "7.3.2.4", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "7.4.3.4", role = semantics),
    reference(spec = media_standards::H266_V4, clause = "7.3.2.9", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "7.4.3.9", role = semantics)
)]
#[wire_scope(
    message,
    doc = "Single SEI message with extended payload type, byte size, and bounded payload.",
    syntax = "7.3.2.3.1",
    semantics = "7.4.2.3.1",
    reference(spec = media_standards::H265_V10, clause = "7.3.5", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "7.4.6", role = semantics),
    reference(spec = media_standards::H266_V4, clause = "7.3.6", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "7.4.7", role = semantics)
)]
#[wire_transient(
    payload_type,
    doc = "SEI payload type summed from zero or more 0xFF extension bytes plus a final byte below 0xFF.",
    note = "The codec and the SEI NAL unit type determine which payload syntax the code selects.",
    syntax = "7.3.2.3.1",
    semantics = "7.4.2.3.1",
    reference(spec = media_standards::H265_V10, clause = "7.3.5", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "7.4.6", role = semantics),
    reference(spec = media_standards::H266_V4, clause = "7.3.6", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "7.4.7", role = semantics),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.1", role = syntax)
)]
#[wire_transient(
    payload_size,
    unit = "bytes",
    doc = "Declared RBSP byte length of sei_payload(), excluding emulation-prevention bytes.",
    note = "Encoded as zero or more 0xFF bytes summed with a final byte below 0xFF.",
    syntax = "7.3.2.3.1",
    semantics = "7.4.2.3.1",
    reference(spec = media_standards::H265_V10, clause = "7.3.5", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "7.4.6", role = semantics),
    reference(spec = media_standards::H266_V4, clause = "7.3.6", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "7.4.7", role = semantics)
)]
#[wire_scope(
    payload,
    doc = "Bounded SEI message payload dispatched by payload_type.",
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.1", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.2", role = semantics)
)]
#[wire_opaque(
    payload_bytes,
    doc = "Unparsed byte-aligned remainder of an SEI payload.",
    syntax = "Annex D.1",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.1", role = syntax)
)]
#[wire_opaque(
    payload_bits,
    doc = "Unparsed sub-byte bits remaining before byte alignment inside an SEI payload.",
    syntax = "Annex D.1",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.1", role = syntax)
)]
#[wire_transient(
    reserved_payload_extension_data,
    doc = "Forward-compatible reserved extension bits trailing a recognized SEI payload.",
    note = "Consumes all extra payload bits before the final alignment 1-bit.",
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.1", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.2", role = semantics)
)]
#[wire_transient(
    payload_bit_equal_to_one,
    doc = "Mandatory 1-bit separating SEI payload or extension data from byte-alignment zero bits.",
    note = "Must be equal to 1 (bit_equal_to_one in AVC Annex D.1; payload_bit_equal_to_one in HEVC Annex D.2).",
    syntax = "Annex D.1",
    constraint = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = constraint),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.1", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.2", role = constraint)
)]
#[wire_transient(
    payload_bit_equal_to_zero,
    doc = "Zero padding bits aligning a non-byte-aligned SEI payload to a byte boundary.",
    note = "Each bit must be equal to 0 (bit_equal_to_zero in AVC Annex D.1; payload_bit_equal_to_zero in HEVC Annex D.2).",
    syntax = "Annex D.1",
    constraint = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = constraint),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.1", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.2", role = constraint)
)]
#[wire_computed(
    timing_context,
    local,
    doc = "Missing SPS timing context for buffering_period (type 0) or pic_timing (type 1).",
    note = "Derived from payload_type and caller-supplied active SPS VUI/HRD parameters; occupies zero wire bits."
)]
#[wire_opaque(
    user_data_payload_byte,
    doc = "Opaque payload bytes remaining in a registered T.35 (type 4) or unregistered (type 5) user-data SEI message.",
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H274_V4, clause = "8.3.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.3.2", role = semantics),
    reference(spec = media_standards::H274_V4, clause = "8.4.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.4.2", role = semantics)
)]
#[wire_scope(
    display_primaries,
    doc = "Mastering display CIE 1931 chromaticity primary pair (index 0=green, 1=blue, 2=red for RGB displays).",
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H274_V4, clause = "8.9.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.9.2", role = semantics)
)]
#[wire_transient(
    display_primaries_x,
    unit = "0.00002",
    doc = "Normalized CIE 1931 x chromaticity coordinate of mastering display primary c.",
    note = "16-bit unsigned integer in increments of 0.00002 (range 0..=50000).",
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H274_V4, clause = "8.9.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.9.2", role = semantics)
)]
#[wire_transient(
    display_primaries_y,
    unit = "0.00002",
    doc = "Normalized CIE 1931 y chromaticity coordinate of mastering display primary c.",
    note = "16-bit unsigned integer in increments of 0.00002 (range 0..=50000).",
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H274_V4, clause = "8.9.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.9.2", role = semantics)
)]
#[wire_transient(
    white_point_x,
    unit = "0.00002",
    doc = "Normalized CIE 1931 x chromaticity coordinate of the mastering display white point.",
    note = "16-bit unsigned integer in increments of 0.00002 (range 0..=50000).",
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H274_V4, clause = "8.9.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.9.2", role = semantics)
)]
#[wire_transient(
    white_point_y,
    unit = "0.00002",
    doc = "Normalized CIE 1931 y chromaticity coordinate of the mastering display white point.",
    note = "16-bit unsigned integer in increments of 0.00002 (range 0..=50000).",
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H274_V4, clause = "8.9.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.9.2", role = semantics)
)]
#[wire_transient(
    max_display_mastering_luminance,
    unit = "0.0001 cd/m^2",
    doc = "Nominal maximum luminance of the mastering display.",
    note = "32-bit unsigned value in units of 0.0001 cd/m^2; must exceed min_display_mastering_luminance.",
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H274_V4, clause = "8.9.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.9.2", role = semantics)
)]
#[wire_transient(
    min_display_mastering_luminance,
    unit = "0.0001 cd/m^2",
    doc = "Nominal minimum luminance of the mastering display.",
    note = "32-bit unsigned value in units of 0.0001 cd/m^2; must be less than max_display_mastering_luminance.",
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H274_V4, clause = "8.9.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.9.2", role = semantics)
)]
#[wire_transient(
    max_content_light_level,
    unit = "cd/m^2",
    doc = "Upper bound for the maximum light level of any single sample in the video sequence (MaxCLL).",
    note = "16-bit unsigned value in cd/m^2; 0 indicates that no maximum is signaled.",
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H274_V4, clause = "8.10.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.10.2", role = semantics)
)]
#[wire_transient(
    max_pic_average_light_level,
    unit = "cd/m^2",
    doc = "Upper bound for the maximum frame-average light level across the video sequence (MaxFALL).",
    note = "16-bit unsigned value in cd/m^2; 0 indicates that no maximum is signaled.",
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H274_V4, clause = "8.10.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.10.2", role = semantics)
)]
struct Sei;

#[derive(WireSchema)]
#[wire(
    name = "rbsp_trailing_bits",
    doc = "RBSP termination stop bit and byte-alignment zero padding.",
    spec = media_standards::H264_V15,
    syntax = "7.3.2.11",
    semantics = "7.4.2.11",
    reference(spec = media_standards::H265_V10, clause = "7.3.2.11", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "7.4.3.11", role = semantics),
    reference(spec = media_standards::H266_V4, clause = "7.3.2.16", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "7.4.3.16", role = semantics)
)]
#[wire_transient(
    rbsp_stop_one_bit,
    doc = "Final 1-bit terminating the RBSP string of data bits.",
    note = "Must be equal to 1.",
    constraint = "7.4.2.11",
    reference(spec = media_standards::H265_V10, clause = "7.4.3.11", role = constraint),
    reference(spec = media_standards::H266_V4, clause = "7.4.3.16", role = constraint)
)]
#[wire_transient(
    rbsp_alignment_zero_bit,
    doc = "Zero padding bits appended after rbsp_stop_one_bit to reach the next byte boundary.",
    note = "Each bit must be equal to 0.",
    constraint = "7.4.2.11",
    reference(spec = media_standards::H265_V10, clause = "7.4.3.11", role = constraint),
    reference(spec = media_standards::H266_V4, clause = "7.4.3.16", role = constraint)
)]
#[wire_transient(
    trailing_zero_8bits,
    direct_only,
    doc = "Annex B zero padding bytes following rbsp_trailing_bits() outside the RBSP syntax.",
    note = "Each byte must be 0x00.",
    syntax = "Annex B.1.1",
    semantics = "Annex B.1.2",
    constraint = "Annex B.1.2",
    reference(spec = media_standards::H265_V10, clause = "Annex B.2.1", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex B.2.2", role = semantics),
    reference(spec = media_standards::H265_V10, clause = "Annex B.2.2", role = constraint),
    reference(spec = media_standards::H266_V4, clause = "Annex B.2.1", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "Annex B.2.2", role = semantics),
    reference(spec = media_standards::H266_V4, clause = "Annex B.2.2", role = constraint)
)]
struct Trailing;

struct PictureType(&'static str);

impl InspectLabel for PictureType {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(self.0.into())
    }
}

/// Inspect the escaped AUD body following the one- or two-byte NAL header.
pub fn inspect_aud(ebsp: &[u8], is_hevc: bool) -> SyntaxTree {
    inspect_rbsp(Aud::SCHEMA.root, ebsp, |c| {
        check_ebsp_len(ebsp.len())?;
        let field = if is_hevc {
            Aud::F.pic_type
        } else {
            Aud::F.primary_pic_type
        };
        let picture = c.try_map_bits(field, 3, |value| {
            let label = match value {
                0 => "I",
                1 => "I, P",
                2 => "I, P, B",
                _ if is_hevc => return Err(WireCodecError::InvalidData("reserved HEVC pic_type")),
                3 => "SI",
                4 => "SI, SP",
                5 => "I, SI",
                6 => "I, SI, P, SP",
                _ => "I, SI, P, SP, B",
            };
            Ok(PictureType(label))
        });
        if matches!(picture, Err(WireCodecError::UnexpectedEof { .. })) {
            return picture.map(|_| ());
        }
        let trailing = trailing_bits(c, 4);
        picture.and(trailing)
    })
    .tree
}

/// Validated SEI message envelope. The callback can only read the
/// declared number of logical payload bytes, even across EBSP escapes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeiPayload {
    pub kind: u32,
    pub size: u32,
}

/// How to finish the current bounded payload after its selected syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeiRemainder {
    /// Interpret extension and alignment bits after a complete message.
    Extension,
    /// Keep unknown or context-dependent fields unparsed.
    Opaque,
}

/// Only a decoded payload type can attribute a failure to a message.
/// The SEI envelope and the optional tree have independent limits.
#[derive(Debug, thiserror::Error)]
pub enum SeiError {
    #[error("{0}")]
    Framing(#[from] WireCodecError),
    #[error("SEI message {index}, payload type {kind}: {source}")]
    Message {
        index: u32,
        kind: u32,
        #[source]
        source: WireCodecError,
    },
    #[error("SEI byte budget exceeded")]
    Limit(#[source] WireCodecError),
    #[error("SEI scan cancelled")]
    Cancelled,
}

/// H.266 V4 D.2.1 assigns different payload syntaxes to the two SEI NAL types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VvcSei {
    Prefix,
    Suffix,
}

impl VvcSei {
    /// Consume one bounded SEI EBSP. Both paths validate the entire envelope,
    /// even if the optional syntax tree runs out of space.
    pub fn read<C: ByteCursor>(self, c: &mut C, field: FieldSpec) -> Result<(), SeiError> {
        let start = c.current_byte_offset() as u32;
        let ebsp = c.remaining_bytes(field);
        let parse = |b: &mut SeiReader<'_>| {
            read_sei(b, &ebsp, SeiMode::Vvc(self), |_, _| {
                Ok(SeiRemainder::Opaque)
            })
        };
        if C::TRACING {
            let report = inspect_rbsp(Sei::SCHEMA.root, &ebsp, parse);
            c.mount_subtree_here(start, report.tree);
            report.parsed
        } else {
            wire_codec::decode_rbsp(&ebsp, parse)
        }
    }

    fn syntax(self, kind: u32) -> SeiSyntax {
        use VvcSei::{Prefix, Suffix};
        // H.266 V4 D.2.1. Retain the payload bytes for recognized syntaxes
        // without a context-free decoder, as well as for reserved_message().
        SeiSyntax::Other(Some(match (self, kind) {
            (Prefix, 0) => "buffering_period",
            (Prefix, 1) => "pic_timing",
            (_, 3) => "filler_payload",
            (_, 4) => return SeiSyntax::Registered,
            (_, 5) => return SeiSyntax::Unregistered,
            (Prefix, 19) => "film_grain_characteristics",
            (Prefix, 45) => "frame_packing_arrangement",
            (Prefix, 47) => "display_orientation",
            (Prefix, 56) => "green_metadata",
            (Prefix, 129) => "parameter_sets_inclusion_indication",
            (Prefix, 130) => "decoding_unit_info",
            (Suffix, 132) => "decoded_picture_hash",
            (_, 133) => "scalable_nesting",
            (Prefix, 137) => return SeiSyntax::MasteringDisplay,
            (Prefix, 142) => "colour_transform_info",
            (Prefix, 144) => return SeiSyntax::ContentLight,
            (Prefix, 145) => "dependent_rap_indication",
            (Prefix, 147) => "alternative_transfer_characteristics",
            (Prefix, 148) => "ambient_viewing_environment",
            (Prefix, 149) => "content_colour_volume",
            (Prefix, 150) => "equirectangular_projection",
            (Prefix, 153) => "generalized_cubemap_projection",
            (Prefix, 154) => "sphere_rotation",
            (Prefix, 155) => "regionwise_packing",
            (Prefix, 156) => "omni_viewport",
            (Prefix, 165) => "alpha_channel_info",
            (Prefix, 168) => "frame_field_info",
            (Prefix, 177) => "depth_representation_info",
            (Prefix, 179) => "multiview_acquisition_info",
            (Prefix, 180) => "multiview_view_position",
            (Prefix, 200) => "sei_manifest",
            (Prefix, 201) => "sei_prefix_indication",
            (Prefix, 202) => "annotated_regions",
            (Prefix, 203) => "subpic_level_info",
            (Prefix, 204) => "sample_aspect_ratio_info",
            (Prefix, 205) => "shutter_interval_info",
            (Prefix, 206) => "extended_drap_indication",
            (Prefix, 207) => "constrained_rasl_encoding_indication",
            (Prefix, 208) => "scalability_dimension_info",
            (Prefix, 209) => "vdi_sei_envelope",
            (_, 210) => "nn_post_filter_characteristics",
            (_, 211) => "nn_post_filter_activation",
            (Prefix, 212) => "phase_indication",
            (Prefix, 213) => "sei_processing_order",
            (_, 214) => "processing_order_nesting",
            (_, 215) => "encoder_optimization_info",
            (Prefix, 216) => "source_picture_timing_info",
            (_, 217) => "object_mask_info",
            (Prefix, 218) => "modality_info",
            (Prefix, 219) => "text_description",
            (Prefix, 220) => "digitally_signed_content_initialization",
            (_, 221) => "digitally_signed_content_selection",
            (Suffix, 222) => "digitally_signed_content_verification",
            (Suffix, 223) => "generative_face_video",
            (Suffix, 224) => "generative_enhancement_face_video",
            (Prefix, 225) => "ai_usage_restrictions_request",
            (Prefix, 226) => "packed_regions_info",
            (Prefix, 227) => "image_format_metadata",
            _ => "reserved_message",
        }))
    }
}

#[derive(Clone, Copy)]
enum SeiSyntax {
    Registered,
    Unregistered,
    MasteringDisplay,
    ContentLight,
    SpsTiming(&'static str),
    Other(Option<&'static str>),
}

impl SeiSyntax {
    fn label(self) -> Option<&'static str> {
        Some(match self {
            Self::Registered => "user_data_registered_itu_t_t35",
            Self::Unregistered => "user_data_unregistered",
            Self::MasteringDisplay => "mastering_display_colour_volume",
            Self::ContentLight => "content_light_level_info",
            Self::SpsTiming(name) => name,
            Self::Other(name) => return name,
        })
    }
}

enum SeiMode<'a> {
    Inspect(&'a [(u32, &'static str)]),
    Visit(&'a mut dyn FnMut() -> bool),
    Vvc(VvcSei),
}

impl SeiMode<'_> {
    fn syntax(&self, kind: u32) -> SeiSyntax {
        match self {
            Self::Vvc(placement) => placement.syntax(kind),
            Self::Visit(_) => SeiSyntax::Other(None),
            Self::Inspect(extra_names) => match kind {
                0 => SeiSyntax::SpsTiming("buffering_period"),
                1 => SeiSyntax::SpsTiming("pic_timing"),
                4 => SeiSyntax::Registered,
                5 => SeiSyntax::Unregistered,
                6 => SeiSyntax::Other(Some("recovery_point")),
                137 => SeiSyntax::MasteringDisplay,
                144 => SeiSyntax::ContentLight,
                _ => SeiSyntax::Other(
                    extra_names
                        .iter()
                        .find_map(|&(id, name)| (id == kind).then_some(name)),
                ),
            },
        }
    }
}

/// Visit selected messages without building a tree or interpreting unrelated
/// payloads. The envelope always consumes the rest of the bounded message.
/// Commit collected values only after the entire RBSP has been accepted.
pub fn visit_sei(
    ebsp: &[u8],
    cancelled: &mut dyn FnMut() -> bool,
    visit: impl FnMut(&mut SeiReader<'_>, SeiPayload) -> WireCodecResult<SeiRemainder>,
) -> Result<(), SeiError> {
    wire_codec::decode_rbsp(ebsp, |c| {
        read_sei(c, ebsp, SeiMode::Visit(cancelled), visit)
    })
}

/// Inspect all SEI messages in an escaped NAL body, without the NAL header.
/// Keep one RBSP cursor across all messages because an escape can straddle two messages.
pub fn inspect_sei(ebsp: &[u8]) -> SyntaxTree {
    inspect_sei_with(ebsp, &[], |_, _| Ok(SeiRemainder::Opaque))
}

/// Parse common SEI fields and delegate codec-specific payloads to `decode`.
/// `extra_names` labels payload types specific to the calling codec.
/// The callback distinguishes extension bits from an opaque remainder.
/// Both stay within the declared message even after a partial-byte field.
pub fn inspect_sei_with(
    ebsp: &[u8],
    extra_names: &[(u32, &'static str)],
    decode: impl FnMut(&mut SeiReader<'_>, SeiPayload) -> WireCodecResult<SeiRemainder>,
) -> SyntaxTree {
    inspect_rbsp(Sei::SCHEMA.root, ebsp, |c| {
        read_sei(c, ebsp, SeiMode::Inspect(extra_names), decode)
    })
    .tree
}

fn read_sei(
    c: &mut SeiReader<'_>,
    ebsp: &[u8],
    mut mode: SeiMode<'_>,
    mut decode: impl FnMut(&mut SeiReader<'_>, SeiPayload) -> WireCodecResult<SeiRemainder>,
) -> Result<(), SeiError> {
    check_ebsp_len(ebsp.len()).map_err(SeiError::Limit)?;
    // A byte-aligned message cannot start at the final stop bit. Find the
    // last nonzero octet once, avoiding quadratic scans on empty messages.
    // Validate the stop and alignment bits separately, even if malformed.
    let last_nonzero = ebsp
        .iter()
        .enumerate()
        .rposition(|(i, &b)| {
            // A capture may have escaped the zero padding as well. Keep the
            // original offset, but never treat its EPB as another message.
            b != 0 && !(b == 3 && i >= 2 && ebsp[i - 2..].starts_with(&[0, 0, 3, 0]))
        })
        .unwrap_or(0);
    let mut index = 0;
    let mut invalid = None;
    while (c.current_pos().byte as usize) < last_nonzero || (index == 0 && c.more_rbsp_data()) {
        // Finish the current message before stopping optional inspection.
        // The tree already reports the exhausted budget at this boundary.
        if c.output_omitted() && matches!(mode, SeiMode::Inspect(_)) {
            return invalid.map_or(Ok(()), Err);
        }
        // Visiting uses constant space. Each message consumes at least two
        // bytes of the bounded RBSP, even for an empty payload.
        match &mut mode {
            SeiMode::Inspect(_) if index == 4096 => {
                return Err(
                    WireCodecError::InvalidData("SEI message inspection limit exceeded").into(),
                );
            }
            SeiMode::Visit(cancelled) if index % 256 == 0 => {
                if cancelled() {
                    return Err(SeiError::Cancelled);
                }
            }
            _ => {}
        }
        let mut at_boundary = false;
        let mut payload_type = None;
        let result = c.scope_indexed(Sei::F.message, index, |c| {
            let (kind, syntax) = c.byte_field(
                Sei::F.payload_type,
                |source| {
                    let kind = extended_value(source)?;
                    Ok((kind, mode.syntax(kind)))
                },
                |&(kind, syntax), _| {
                    (
                        SyntaxValue::UInt(kind.into()),
                        syntax.label().map(Cow::Borrowed),
                    )
                },
            )?;
            payload_type = Some(kind);
            let size = c.byte_field(
                Sei::F.payload_size,
                |source| extended_value(source),
                |&size, _| (SyntaxValue::UInt(size.into()), None),
            )?;
            let start = c.logical_bits_read();
            let result = c.with_rbsp_bytes(size as usize, |c| {
                c.scope(Sei::F.payload, |c| {
                    payload(c, syntax, SeiPayload { kind, size }, &mut decode)
                })
            });
            at_boundary = c.is_byte_aligned() && (c.logical_bits_read() - start) / 8 == size;
            result
        });
        if let Err(err) = result {
            let err = match payload_type {
                Some(kind) => SeiError::Message {
                    index,
                    kind,
                    source: err,
                },
                None => SeiError::Framing(err),
            };
            if !at_boundary || matches!(mode, SeiMode::Visit(_)) {
                return Err(err);
            }
            // VVC validates the envelope. A failed optional interpretation
            // of a complete payload stays visible in its own subtree.
            if matches!(mode, SeiMode::Inspect(_)) {
                invalid.get_or_insert(err);
            }
        }
        index += 1;
    }
    trailing_bits(c, 7)?;
    if index == 0 {
        return Err(WireCodecError::InvalidData("missing SEI message").into());
    }
    invalid.map_or(Ok(()), Err)
}

fn payload(
    c: &mut SeiReader<'_>,
    syntax: SeiSyntax,
    message: SeiPayload,
    decode: &mut impl FnMut(&mut SeiReader<'_>, SeiPayload) -> WireCodecResult<SeiRemainder>,
) -> WireCodecResult<()> {
    let start = c.logical_bits_read();
    let SeiPayload { kind, size } = message;
    let parsed = match syntax {
        SeiSyntax::Registered => codec_video_metadata::registered(c).map(|_| SeiRemainder::Opaque),
        SeiSyntax::Unregistered => user_data::unregistered(c, size).map(|_| SeiRemainder::Opaque),
        SeiSyntax::MasteringDisplay | SeiSyntax::ContentLight => {
            hdr(c, syntax).map(|_| SeiRemainder::Opaque)
        }
        _ => decode(c, message),
    };
    // The streaming reader has already consumed all available bits and
    // attached the diagnostic to the field that ran out of data. Do not
    // synthesize an extra empty tail for the declared-but-missing bytes.
    if let Err(err @ WireCodecError::UnexpectedEof { .. }) = parsed {
        return Err(err);
    }
    let used = c.logical_bits_read() - start;
    let remaining = size - used / 8;
    if matches!(parsed, Ok(SeiRemainder::Extension)) {
        return payload_extension(c, remaining);
    }
    if matches!(syntax, SeiSyntax::SpsTiming(_)) && parsed.is_ok() {
        c.computed(Sei::F.timing_context, || {
            (
                SyntaxValue::Text("No unambiguous SPS timing layout".into()),
                None,
            )
        });
    }
    // Keep even a malformed field inside this message. Do not
    // lose later messages when their boundaries are known.
    opaque_tail(c, remaining, kind)?;
    parsed.map(|_| ())
}

/// Check the physical NAL body size before materializing fragmented bytes.
pub fn check_ebsp_len(bytes: usize) -> WireCodecResult<()> {
    if bytes > DEFAULT_MAX_WIRE_FRAME_LEN {
        return Err(WireCodecError::LengthOverflow {
            value: bytes,
            max: DEFAULT_MAX_WIRE_FRAME_LEN,
        });
    }
    Ok(())
}

fn trailing_bits(c: &mut Bits<'_>, alignment: u32) -> WireCodecResult<()> {
    let f = Trailing::F;
    c.scope(Trailing::SCHEMA.root, |c| {
        c.try_map_bit(f.rbsp_stop_one_bit, |v| {
            v.then_some(())
                .ok_or(WireCodecError::InvalidData("expected rbsp_stop_one_bit"))
        })?;
        c.try_map_bits(f.rbsp_alignment_zero_bit, alignment, |v| {
            (v == 0)
                .then_some(())
                .ok_or(WireCodecError::InvalidData("nonzero RBSP alignment bits"))
        })
    })?;
    // Annex-B trailing_zero_8bits are outside the RBSP stop/alignment syntax.
    if c.has_bits(8) {
        c.byte_field(
            f.trailing_zero_8bits,
            |source| {
                while source.has_bits(8) {
                    if source.read_bits(8)? != 0 {
                        return Err(WireCodecError::InvalidData(
                            "nonzero bytes after RBSP trailing bits",
                        ));
                    }
                }
                Ok(())
            },
            byte_range,
        )?;
    }
    Ok(())
}

// Each 0xff extends the type or size by 255. Keep one field even for very
// long runs and never allocate a buffer proportional to a declared size.
fn extended_value(source: &mut impl BitRead) -> WireCodecResult<u32> {
    let mut sum = 0u32;
    loop {
        let byte = source.read_u8(8)?;
        sum = sum
            .checked_add(u32::from(byte))
            .ok_or(WireCodecError::VarIntOverflow("SEI"))?;
        if byte != 0xff {
            return Ok(sum);
        }
    }
}

fn byte_range(_: &(), span: BitSpan) -> (SyntaxValue, Option<Cow<'static, str>>) {
    // BytesRange always references the original escaped buffer. The logical
    // length (excluding any internal EPBs) lives in span.effective_bits.
    (
        SyntaxValue::BytesRange {
            start: span.start.byte,
            len: span.end.byte - span.start.byte,
        },
        None,
    )
}

fn skip_bytes(source: &mut impl BitRead, mut len: u32) -> WireCodecResult<()> {
    // A hostile declared size can overflow when converted to a bit count.
    while len > 0 {
        let bytes = len.min(8);
        source.read_bits(bytes * 8)?;
        len -= bytes;
    }
    Ok(())
}

fn blob(c: &mut Bits<'_>, field: FieldSpec, len: u32) -> WireCodecResult<()> {
    c.byte_field(field, |source| skip_bytes(source, len), byte_range)
}

// Includes the current partially consumed byte, if any.
fn opaque_tail(c: &mut Bits<'_>, mut remaining: u32, kind: u32) -> WireCodecResult<()> {
    if !c.is_byte_aligned() {
        c.bits(Sei::F.payload_bits, 8 - u32::from(c.current_pos().bit))?;
        remaining -= 1;
    }
    if remaining > 0 {
        let field = if matches!(kind, 4 | 5) {
            Sei::F.user_data_payload_byte
        } else {
            Sei::F.payload_bytes
        };
        blob(c, field, remaining)?;
    }
    Ok(())
}

// Annex D: the last one bit of a nonempty tail separates reserved
// extension data from byte alignment. Keep large extensions as one range.
fn payload_extension(c: &mut Bits<'_>, mut remaining: u32) -> WireCodecResult<()> {
    if remaining == 0 {
        return Ok(());
    }
    let f = Sei::F;
    if remaining > 1 && !c.is_byte_aligned() {
        c.bits(
            f.reserved_payload_extension_data,
            8 - u32::from(c.current_pos().bit),
        )?;
        remaining -= 1;
    }
    if remaining > 1 {
        blob(c, f.reserved_payload_extension_data, remaining - 1)?;
    }
    // Only the final byte remains, so probing never scans a large payload.
    while c.more_rbsp_data() {
        c.bit(f.reserved_payload_extension_data)?;
    }
    let marker = c.try_map_bit(f.payload_bit_equal_to_one, |bit| {
        bit.then_some(()).ok_or(WireCodecError::InvalidData(
            "missing SEI payload alignment bit",
        ))
    });
    // Consume the padding even if the marker was invalid, so subsequent
    // messages still start at their declared byte boundary.
    if !c.is_byte_aligned() {
        c.try_map_bits(
            f.payload_bit_equal_to_zero,
            8 - u32::from(c.current_pos().bit),
            |v| {
                (v == 0).then_some(()).ok_or(WireCodecError::InvalidData(
                    "nonzero SEI payload alignment bits",
                ))
            },
        )?;
    }
    marker
}

fn hdr(c: &mut Bits<'_>, syntax: SeiSyntax) -> WireCodecResult<()> {
    let f = Sei::F;
    match syntax {
        SeiSyntax::MasteringDisplay => {
            for i in 0..3 {
                c.scope_indexed(f.display_primaries, i, |c| {
                    c.u16_bits(f.display_primaries_x, 16)?;
                    c.u16_bits(f.display_primaries_y, 16)
                })?;
            }
            c.u16_bits(f.white_point_x, 16)?;
            c.u16_bits(f.white_point_y, 16)?;
            c.u32_bits(f.max_display_mastering_luminance, 32)?;
            c.u32_bits(f.min_display_mastering_luminance, 32)?;
        }
        SeiSyntax::ContentLight => {
            c.u16_bits(f.max_content_light_level, 16)?;
            c.u16_bits(f.max_pic_average_light_level, 16)?;
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxNode, ebsp::rbsp_vec_to_ebsp_bytes};

    fn node<'a>(tree: &'a SyntaxTree, path: &str) -> &'a SyntaxNode {
        tree.find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path} in {tree}"))
    }

    #[test]
    fn length_prefixes_diagnose_empty_nalus_and_preserve_relative_offsets() {
        use LengthPrefixedNalu::{Complete, Empty};

        for width in 1..=4usize {
            let mut data = vec![0; width];
            data.extend(&2u32.to_be_bytes()[4 - width..]);
            data.extend([0x65, 0x88]);
            data.extend(&1u32.to_be_bytes()[4 - width..]);
            data.push(0x41);
            let first = 2 * width;
            let second = first + 2 + width;
            assert!(length_prefixed_nalus(&data, width as u8).eq([
                Empty(0..width),
                Complete(first..first + 2),
                Complete(second..second + 1)
            ]));
        }
        assert!(length_prefixed_nalus(&[], 4).next().is_none());
        assert!(length_prefixed_nalus(&[0; 8], 4).eq([Empty(0..4), Empty(4..8)]));
    }

    #[test]
    fn length_prefix_errors_distinguish_missing_payload_and_partial_prefix() {
        use LengthPrefixedNalu::{Complete, InvalidWidth, Truncated, TruncatedPrefix};

        assert!(
            length_prefixed_nalus(&[0, 1, 0x65, 0], 2).eq([Complete(2..3), TruncatedPrefix(3..4)])
        );
        assert!(length_prefixed_nalus(&[1, 0x65, 2], 1).eq([
            Complete(1..2),
            Truncated {
                prefix: 2..3,
                declared: 2,
                available: 3..3
            }
        ]));
        assert!(
            length_prefixed_nalus(&[0xff, 0xff, 0xff, 0xff, 0x41], 4).eq([Truncated {
                prefix: 0..4,
                declared: u32::MAX as usize,
                available: 4..5
            }])
        );
        for width in [0, 5, u8::MAX] {
            assert!(length_prefixed_nalus(&[0, 1], width).eq([InvalidWidth(width)]));
        }
    }

    #[test]
    fn aud_validates_codec_specific_codes_stop_alignment_and_annex_b_padding() {
        let avc = inspect_aud(&[0xf0, 0, 0], false);
        assert!(avc.diagnostics.is_empty());
        assert_eq!(node(&avc, "primary_pic_type").value, SyntaxValue::UInt(7));
        assert_eq!(
            node(&avc, "rbsp_stop_one_bit").span.start,
            BitPos::new(0, 3)
        );
        assert_eq!(node(&avc, "rbsp_alignment_zero_bit").span.effective_bits, 4);
        assert_eq!(node(&avc, "trailing_zero_8bits").span.byte_range(), 1..3);
        let hevc = inspect_aud(&[0x50], true);
        assert!(hevc.diagnostics.is_empty());
        assert_eq!(node(&hevc, "pic_type").value, SyntaxValue::UInt(2));
        for (bytes, name) in [
            (&[0x70][..], "pic_type"),
            (&[0x40][..], "rbsp_stop_one_bit"),
            (&[0x51][..], "rbsp_alignment_zero_bit"),
            (&[0x50, 1][..], "trailing_zero_8bits"),
        ] {
            let tree = inspect_aud(bytes, true);
            assert_eq!(node(&tree, name).status, NodeStatus::Invalid);
            assert_eq!(tree.diagnostics[0].node_id, node(&tree, name).id);
        }
        assert_eq!(
            node(&inspect_aud(&[], false), "primary_pic_type").status,
            NodeStatus::Truncated
        );
    }

    #[test]
    fn escaped_zero_padding_does_not_create_an_extra_sei_message() {
        let tree = inspect_sei(&[42, 1, 7, 0x80, 0, 0, 3, 0, 0, 3, 0]);
        assert!(tree.diagnostics.is_empty(), "{tree}");
        assert!(tree.find_by_path("message[1]").is_none());
        assert_eq!(
            node(&tree, "rbsp_stop_one_bit").span.start,
            BitPos::from_byte(3)
        );
        assert_eq!(node(&tree, "trailing_zero_8bits").span.byte_range(), 4..11);
        assert_eq!(tree.ebsp_escapes, [6, 9]);
    }

    #[test]
    fn sei_spans_exclude_leading_escapes_and_include_internal_escapes() {
        // The next type starts after an EPB caused by the PREVIOUS message.
        let raw = [42, 5, 0, 0, 3, 1, 0, 0, 3, 1, 1, 0x80, 0x80, 0, 0];
        let tree = inspect_sei(&raw);
        assert!(tree.diagnostics.is_empty(), "{tree}");
        assert_eq!(tree.ebsp_escapes, [4, 8]);
        let blob = node(&tree, "message[0].payload.payload_bytes");
        assert_eq!(blob.value, SyntaxValue::BytesRange { start: 2, len: 6 });
        assert_eq!(blob.span.effective_bits, 40);
        assert_eq!(
            tree.node_at_bit(BitPos::from_byte(4)),
            BitHit::EmulationPreventionByte {
                byte: 4,
                enclosing_node: Some(blob.id),
            }
        );
        assert_eq!(node(&tree, "message[1]").span.byte_range(), 9..12);
        assert_eq!(
            node(&tree, "message[1].payload_type").span.byte_range(),
            9..10
        );
        assert_eq!(
            node(&tree, "rbsp_stop_one_bit").span.start,
            BitPos::from_byte(12)
        );
        assert_eq!(node(&tree, "trailing_zero_8bits").span.byte_range(), 13..15);
    }

    #[test]
    fn sei_user_data_has_uuid_t35_extension_and_logical_boundaries() {
        let mut rbsp = vec![5, 18];
        rbsp.extend(0..16);
        rbsp.extend([0xaa, 0xbb, 4, 3, 0xff, 0x45, 0xde, 0x80]);
        let tree = inspect_sei(&rbsp);
        assert!(tree.diagnostics.is_empty());
        assert_eq!(
            node(&tree, "uuid_iso_iec_11578").value,
            SyntaxValue::Text("00010203-0405-0607-0809-0a0b0c0d0e0f".into())
        );
        assert_eq!(
            node(&tree, "message[0].payload.user_data_payload_byte")
                .span
                .byte_range(),
            18..20
        );
        assert_eq!(
            node(&tree, "itu_t_t35_country_code_extension_byte").value,
            SyntaxValue::UInt(0x45)
        );
        assert_eq!(
            node(&tree, "message[1].payload.user_data_payload_byte")
                .span
                .byte_range(),
            24..25
        );
    }

    #[test]
    fn sei_hdr_fields_and_extended_lengths_are_traced_without_per_byte_nodes() {
        let mut rbsp = vec![137, 24];
        for xy in 1u16..=8 {
            rbsp.extend(xy.to_be_bytes());
        }
        rbsp.extend(10_000_000u32.to_be_bytes());
        rbsp.extend(1u32.to_be_bytes());
        rbsp.extend([144, 4, 3, 0xe8, 1, 0x90, 0xff, 0xff, 1, 0xff, 2]);
        rbsp.extend([0x55; 257]);
        rbsp.push(0x80);
        let tree = inspect_sei(&rbsp_vec_to_ebsp_bytes(rbsp));
        assert!(tree.diagnostics.is_empty());
        assert_eq!(
            node(&tree, "display_primaries[2].display_primaries_y").value,
            SyntaxValue::UInt(6)
        );
        assert_eq!(
            node(&tree, "min_display_mastering_luminance").value,
            SyntaxValue::UInt(1)
        );
        assert_eq!(
            node(&tree, "max_content_light_level").value,
            SyntaxValue::UInt(1000)
        );
        assert_eq!(
            node(&tree, "max_pic_average_light_level").value,
            SyntaxValue::UInt(400)
        );
        assert_eq!(
            node(&tree, "message[2].payload_type").value,
            SyntaxValue::UInt(511)
        );
        assert_eq!(
            node(&tree, "message[2].payload_size").value,
            SyntaxValue::UInt(257)
        );
        assert_eq!(node(&tree, "payload_bytes").span.effective_bits, 257 * 8);
        assert!(tree.nodes.len() < 50);
    }

    #[test]
    fn bounded_payload_stops_at_logical_end_and_resumes_after_an_escape() {
        let raw = [6, 3, 0, 0, 3, 0, 1, 2, 0x12, 0x34, 0x80];
        let tree = inspect_sei_with(&raw, &[], |b, message| {
            let kind = message.kind;
            if kind == 6 {
                assert!(b.has_bits(24));
                assert!(!b.has_bits(25));
                assert!(!b.more_rbsp_data());
                b.ue(Sei::F.payload_bits)?;
            }
            Ok(SeiRemainder::Opaque)
        });
        let first = node(&tree, "message[0]");
        assert_eq!(first.status, NodeStatus::Truncated);
        assert_eq!(first.span.byte_range(), 0..6);
        assert_eq!(first.span.effective_bits, 40);
        assert_eq!(
            node(&tree, "message[0].payload.payload_bits")
                .span
                .byte_range(),
            2..6
        );
        assert_eq!(tree.ebsp_escapes, [4]);
        assert_eq!(
            node(&tree, "message[1].payload.payload_bytes")
                .span
                .byte_range(),
            8..10
        );
        assert_eq!(node(&tree, "message[1]").status, NodeStatus::Ok);
    }

    #[test]
    fn extensions_invalid_alignment_and_partial_context_preserve_later_messages() {
        let raw = [
            6, 3, 0xf5, 0x11, 0x20, 6, 1, 0x80, 0, 2, 0xda, 0xff, 42, 1, 0x55, 0x80,
        ];
        let tree = inspect_sei_with(&raw, &[], |b, message| {
            let kind = message.kind;
            if kind == 6 || kind == 0 {
                b.bit(Sei::F.reserved_payload_extension_data)?;
            }
            Ok(if kind == 6 {
                SeiRemainder::Extension
            } else {
                SeiRemainder::Opaque
            })
        });
        let marker = node(&tree, "message[0].payload.payload_bit_equal_to_one");
        assert_eq!(marker.span.start, BitPos::new(4, 2));
        assert_eq!(node(&tree, "message[1]").status, NodeStatus::Invalid);
        assert_eq!(node(&tree, "message[1]").span.byte_range(), 5..8);
        assert_eq!(tree.diagnostics.len(), 1);
        assert_eq!(
            node(&tree, "message[2].payload.payload_bits")
                .span
                .effective_bits,
            7
        );
        assert_eq!(
            node(&tree, "message[2].payload.payload_bytes")
                .span
                .byte_range(),
            11..12
        );
        assert!(
            tree.find_by_path("message[2].payload.timing_context")
                .is_some()
        );
        assert_eq!(node(&tree, "message[3]").span.byte_range(), 12..15);
        assert_eq!(
            node(&tree, "rbsp_stop_one_bit").span.start,
            BitPos::from_byte(15)
        );
    }

    #[test]
    fn truncated_dynamic_hdr_stops_before_the_next_sei_even_if_the_next_byte_fits() {
        let data = [
            0xb5, 0, 0x3c, 0, 1, 4, 1, 0x40, 0, 0x1f, 0x41, 0x86, 0xa0, 0x9c, 0x40, 0x3a, 0x98,
            0x13, 0x88, 8, 0x28, 0x2e, 0xe2, 0xfa, 0x71, 0, 0x40, 0x4c, 0x80, 0xe1, 8, 0xc8, 0x96,
            0x24, 0,
        ];
        for end in 6..=data.len() {
            let mut raw = vec![4, end as u8];
            raw.extend_from_slice(&data[..end]);
            raw.extend([144, 4, 3, 0xe8, 1, 0x90, 0x80]);
            let tree = inspect_sei(&raw);
            let message = node(&tree, "message[0]");
            assert_eq!(message.span.end, BitPos::from_byte(2 + end));
            if end == data.len() {
                assert!(tree.diagnostics.is_empty() && !tree.is_partial());
                let knee = node(
                    &tree,
                    "message[0].payload.hdr10_plus.mapping[0].knee_point_x",
                );
                assert_eq!(knee.value, SyntaxValue::UInt(800));
                assert_eq!(knee.span.start, BitPos::new(29, 2));
                assert!(
                    matches!(tree.node_at_bit(knee.span.start),BitHit::Node(id) if id == knee.id)
                );
            } else {
                assert_eq!(message.status, NodeStatus::Truncated, "{end}");
                assert!(
                    tree.diagnostics
                        .iter()
                        .all(|d| d.span.end <= message.span.end)
                );
            }
            assert_eq!(
                node(&tree, "message[1].payload.max_content_light_level").value,
                SyntaxValue::UInt(1000)
            );
            assert_eq!(node(&tree, "message[1]").status, NodeStatus::Ok);
        }
    }

    #[test]
    fn registered_captions_are_identified_and_bound_to_their_own_message() {
        let mut rbsp = vec![];
        for (provider, count) in [(0x31, 1), (0x31, 2), (0x3c, 1)] {
            rbsp.extend([4, 14, 0xb5, 0, provider]);
            rbsp.extend(b"GA94");
            rbsp.extend([3, 0xc0 | count, 0xff, 0xfc, 0x94, 0x2c, 0xff]);
        }
        rbsp.push(0x80);
        let tree = inspect_sei(&rbsp);
        assert_eq!(node(&tree, "cc_count").value, SyntaxValue::UInt(1));
        assert_eq!(
            node(&tree, "cc_construct[0].cc_valid").value,
            SyntaxValue::Bool(true)
        );
        assert_eq!(
            node(&tree, "cc_construct[0].cc_data_1").span.byte_range(),
            13..14
        );
        assert_eq!(
            node(&tree, "cc_construct[0].cc_data_2").value,
            SyntaxValue::UInt(0x2c)
        );
        assert_eq!(node(&tree, "message[1]").status, NodeStatus::Truncated);
        assert_eq!(node(&tree, "message[1]").span.byte_range(), 16..32);
        assert_eq!(node(&tree, "message[2]").status, NodeStatus::Ok);
        assert!(
            tree.find_by_path("message[2].payload.user_identifier")
                .is_none()
        );
        assert_eq!(
            node(&tree, "message[2].payload.provider_oriented_code").value,
            SyntaxValue::UInt(u16::from_be_bytes(*b"GA").into())
        );
        assert_eq!(
            node(&tree, "message[2].payload.user_data_payload_byte")
                .span
                .byte_range(),
            39..48
        );
    }

    #[test]
    fn repeated_caption_lists_stop_at_a_message_boundary() {
        let mut message = vec![4, 104, 0xb5, 0, 0x31];
        message.extend(b"GA94");
        message.extend([3, 0xdf, 0xff]);
        for _ in 0..31 {
            message.extend([0xfc, 1, 2]);
        }
        message.push(0xff);
        // Each of the 31 caption constructs contributes five fields.
        // Leave at least one more message after the budget is exhausted.
        let mut rbsp = message.repeat(SyntaxTree::MAX_NODES / (31 * 5) + 2);
        rbsp.push(0x80);
        let tree = inspect_sei(&rbsp);
        let root = tree.root().unwrap();
        let end = root.span.end.byte as usize;
        assert!(tree.output_budget_exhausted);
        assert_eq!(tree.nodes.len(), SyntaxTree::MAX_NODES);
        assert_eq!(tree.diagnostics.len(), 1);
        assert!(tree.diagnostics[0].message.contains("budget"));
        assert_eq!(tree.diagnostics[0].node_id, root.id);
        assert_eq!(tree.diagnostics[0].span.start, root.span.end);
        assert_eq!(root.status, NodeStatus::Ok);
        assert!((message.len()..rbsp.len() - 1).contains(&end));
        assert_eq!(end % message.len(), 0);
        assert_eq!(root.span.end, BitPos::from_byte(end));
    }

    #[test]
    fn small_sei_messages_still_obey_the_count_limit() {
        let mut rbsp = [42, 1, 0x55].repeat(4097);
        rbsp.push(0x80);
        let tree = inspect_sei(&rbsp);
        assert_eq!(tree.diagnostics.len(), 1);
        assert!(tree.diagnostics[0].message.contains("inspection limit"));
        assert_eq!(tree.root().unwrap().span.end, BitPos::from_byte(4096 * 3));
    }

    #[test]
    fn encoder_uuid_controls_text_preview_without_replacing_raw_bytes() {
        let mut rbsp = Vec::new();
        for (id, name) in [
            (0xdc45e9bd_e6d9_48b7_962c_d820d923eeefu128, "x264"),
            (0x2ca2de09_b517_47db_bb55_a4fe7fc2fc4eu128, "x265"),
            (1, "x265"),
        ] {
            rbsp.extend([5, 21]);
            rbsp.extend(id.to_be_bytes());
            rbsp.extend(name.as_bytes());
            rbsp.push(0);
        }
        rbsp.push(0x80);
        let tree = inspect_sei(&rbsp_vec_to_ebsp_bytes(rbsp));
        assert!(tree.diagnostics.is_empty(), "{tree}");
        for (i, name) in ["x264", "x265"].iter().enumerate() {
            let field = node(&tree, &format!("message[{i}].payload.encoder_info"));
            assert_eq!(field.meaning.as_deref(), Some(*name));
            assert_eq!(field.span.effective_bits, 40);
            assert!(matches!(
                field.value,
                SyntaxValue::BytesRange { len: 5, .. }
            ));
        }
        assert!(
            tree.find_by_path("message[2].payload.encoder_info")
                .is_none()
        );
        assert_eq!(
            node(&tree, "message[2].payload.user_data_payload_byte")
                .span
                .effective_bits,
            40
        );
    }

    #[test]
    fn short_declared_payload_does_not_read_the_next_message() {
        let tree = inspect_sei(&[5, 2, 1, 2, 4, 1, 0xff, 144, 4, 0x03, 0xe8, 1, 0x90, 0x80]);
        assert_eq!(tree.diagnostics.len(), 2);
        assert_eq!(node(&tree, "message[0]").span.byte_range(), 0..4);
        assert_eq!(node(&tree, "message[1]").span.byte_range(), 4..7);
        assert_eq!(node(&tree, "message[2]").status, NodeStatus::Ok);
        assert_eq!(
            node(&tree, "max_content_light_level").value,
            SyntaxValue::UInt(1000)
        );
        assert_eq!(
            node(&tree, "rbsp_stop_one_bit").span.start,
            BitPos::from_byte(13)
        );
    }

    #[test]
    fn truncated_or_hostile_sei_preserves_available_wire_spans_and_diagnostics() {
        let mut ebsp = vec![42];
        ebsp.extend([0xff; 4096]);
        ebsp.extend([0, 0, 0, 3, 1]);
        let tree = inspect_sei(&ebsp);
        let payload = node(&tree, "payload_bytes");
        assert_eq!(payload.status, NodeStatus::Truncated);
        assert_eq!(payload.span.byte_range(), 4098..4102);
        assert_eq!(payload.span.effective_bits, 24);
        assert_eq!(tree.ebsp_escapes, [4100]);
        assert!(tree.nodes.len() < 10);
        assert_eq!(tree.diagnostics[0].span, payload.span);
        for (bytes, field) in [
            (&[0xff, 0xff][..], "payload_type"),
            (&[42, 0xff][..], "payload_size"),
            (&[5, 16, 1, 2][..], "uuid_iso_iec_11578"),
            (&[42, 1, 0x80][..], "rbsp_stop_one_bit"),
        ] {
            let truncated = inspect_sei(bytes);
            assert_eq!(node(&truncated, field).status, NodeStatus::Truncated);
            assert_eq!(truncated.diagnostics.len(), 1, "{truncated}");
            assert_eq!(truncated.diagnostics[0].node_id, node(&truncated, field).id);
        }
        assert_eq!(
            node(&inspect_sei(&[42, 1, 1, 0x81]), "rbsp_alignment_zero_bit").status,
            NodeStatus::Invalid
        );
        assert!(!inspect_sei(&[]).diagnostics.is_empty());
        assert!(!inspect_sei(&[0x80]).diagnostics.is_empty());
    }

    #[test]
    fn annex_b_framing_reports_all_three_byte_stream_definitions() {
        use crate::annexb::AnnexB;
        use wire_codec::WireInspectWith;

        // Each codec cites its own Annex B byte-stream clauses.
        let annexb = AnnexB::inspect_slice_with(&[0, 0, 0, 1, 0x09, 0xf0, 0], 4..6);
        assert!(annexb.parsed.is_ok());
        let sc_refs: Vec<_> = node(&annexb.tree, "start_code")
            .semantics()
            .refs()
            .map(|r| r.citation())
            .collect();
        assert!(sc_refs.iter().any(|c| c == "ITU-T H.264 Annex B.1.1"));
        assert!(sc_refs.iter().any(|c| c == "ITU-T H.265 Annex B.2.1"));
        assert!(sc_refs.iter().any(|c| c == "ITU-T H.266 Annex B.2.1"));
        assert!(
            node(&annexb.tree, "trailing_zero_8bits")
                .semantics()
                .field
                .semantics
                .note
                .is_some()
        );
    }

    #[test]
    fn delimiters_keep_picture_types_separate_from_annex_b_padding() {
        use wire_codec::CitationPolicy;

        let avc_aud = inspect_aud(&[0xf0, 0], false);
        let avc_pic = node(&avc_aud, "primary_pic_type").semantics();
        assert_eq!(
            avc_pic.field.semantics.citation_policy,
            CitationPolicy::DirectOnly
        );
        let avc_refs: Vec<_> = avc_pic.refs().map(|r| r.citation()).collect();
        assert!(avc_refs.iter().all(|c| c.starts_with("ITU-T H.264")));
        assert!(avc_refs.iter().any(|c| c == "ITU-T H.264 Table 7-5"));
        let tz_refs: Vec<_> = node(&avc_aud, "trailing_zero_8bits")
            .semantics()
            .refs()
            .map(|r| r.citation())
            .collect();
        assert!(tz_refs.iter().any(|c| c == "ITU-T H.264 Annex B.1.1"));
        assert!(tz_refs.iter().any(|c| c == "ITU-T H.265 Annex B.2.1"));
        assert!(!tz_refs.iter().any(|c| c.contains("7.3.2.11")));

        let hevc_aud = inspect_aud(&[0x50], true);
        let hevc_pic = node(&hevc_aud, "pic_type").semantics();
        assert_eq!(
            hevc_pic.field.semantics.citation_policy,
            CitationPolicy::DirectOnly
        );
        let hevc_refs: Vec<_> = hevc_pic.refs().map(|r| r.citation()).collect();
        assert!(hevc_refs.iter().all(|c| c.starts_with("ITU-T H.265")));
        assert!(hevc_refs.iter().any(|c| c == "ITU-T H.265 Table 7-2"));
    }

    #[test]
    fn avc_and_hevc_keep_their_existing_shared_and_codec_specific_sei_labels() {
        let tree = inspect_sei_with(
            &[6, 1, 0x80, 132, 1, 0xaa, 0x80],
            &[(132, "decoded_picture_hash")],
            |_, _| Ok(SeiRemainder::Opaque),
        );
        for (index, name) in ["recovery_point", "decoded_picture_hash"]
            .into_iter()
            .enumerate()
        {
            let field = node(&tree, &format!("message[{index}].payload_type"));
            assert_eq!(field.meaning.as_deref(), Some(name));
        }
    }

    #[test]
    fn sei_timing_diagnostic_is_local_but_hdr_values_cite_annex_d() {
        use wire_codec::CitationPolicy;

        let timing_tree = inspect_sei(&[1, 1, 0x00, 0x80]);
        let timing_sem = node(&timing_tree, "message[0].payload.timing_context").semantics();
        assert_eq!(
            timing_sem.field.semantics.citation_policy,
            CitationPolicy::Local
        );
        assert_eq!(timing_sem.refs().count(), 0);

        // HDR SEI units and Annex D citations.
        let mut hdr_rbsp = vec![137, 24];
        for xy in 1u16..=8 {
            hdr_rbsp.extend(xy.to_be_bytes());
        }
        hdr_rbsp.extend(10_000_000u32.to_be_bytes());
        hdr_rbsp.extend(1u32.to_be_bytes());
        hdr_rbsp.extend([144, 4, 3, 0xe8, 1, 0x90, 0x80]);
        let hdr_tree = inspect_sei(&rbsp_vec_to_ebsp_bytes(hdr_rbsp));
        let px = node(&hdr_tree, "display_primaries[0].display_primaries_x");
        assert_eq!(px.desc.unit, Some("0.00002"));
        assert_eq!(
            px.semantics().refs().next().unwrap().citation(),
            "ITU-T H.264 Annex D.1"
        );
        assert_eq!(
            node(&hdr_tree, "max_display_mastering_luminance").desc.unit,
            Some("0.0001 cd/m^2")
        );
        assert_eq!(
            node(&hdr_tree, "max_content_light_level").desc.unit,
            Some("cd/m^2")
        );
    }

    #[test]
    fn registered_captions_cite_their_external_sources_and_encoder_text_is_local() {
        use wire_codec::CitationPolicy;

        let mut user_rbsp = vec![4, 14, 0xb5, 0, 0x31];
        user_rbsp.extend(b"GA94");
        user_rbsp.extend([3, 0xc1, 0xff, 0xfc, 0x94, 0x2c, 0xff]);
        user_rbsp.extend([5, 21]);
        user_rbsp.extend(0xdc45e9bd_e6d9_48b7_962c_d820d923eeefu128.to_be_bytes());
        user_rbsp.extend(b"x264\0");
        user_rbsp.push(0x80);
        let user_tree = inspect_sei(&rbsp_vec_to_ebsp_bytes(user_rbsp));
        for cited in ["itu_t_t35_country_code", "uuid_iso_iec_11578"] {
            let refs: Vec<_> = node(&user_tree, cited)
                .semantics()
                .refs()
                .map(|r| r.citation())
                .collect();
            assert!(refs.iter().any(|c| c == "ITU-T H.264 Annex D.1"), "{cited}");
            assert!(refs.iter().any(|c| c == "ITU-T H.265 Annex D.2"), "{cited}");
        }
        assert_eq!(
            node(&user_tree, "encoder_info")
                .semantics()
                .field
                .semantics
                .citation_policy,
            CitationPolicy::Local
        );
        assert!(
            node(&user_tree, "encoder_info")
                .semantics()
                .refs()
                .next()
                .is_none()
        );
        for (external, spec, clause) in [
            (
                "itu_t_t35_country_code",
                &media_standards::T35_2000,
                "Annex A",
            ),
            ("itu_t_t35_provider_code", &media_standards::T35_2000, "3.2"),
            (
                "itu_t_t35_provider_code",
                &media_standards::SCTE_128_1_2013,
                "8.1",
            ),
            (
                "user_identifier",
                &media_standards::ATSC_A53_4_2007,
                "6.2.3",
            ),
            ("cc_data", &media_standards::ATSC_A53_4_2007, "Table 6.7"),
            ("cc_count", &media_standards::ATSC_A53_4_2007, "6.2.3.1"),
            (
                "cc_construct[0].cc_valid",
                &media_standards::ATSC_A53_4_2007,
                "6.2.3.1",
            ),
        ] {
            let sem = node(&user_tree, external).semantics();
            assert!(sem.field.semantics.summary.is_some(), "{external}");
            assert!(
                sem.refs()
                    .any(|r| r.spec == spec && r.clause == Some(clause)),
                "{external}"
            );
            assert!(
                !sem.sources()
                    .any(|(origin, _)| origin == wire_codec::RefOrigin::Schema)
            );
        }
    }
}
