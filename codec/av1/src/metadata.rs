//! AV1 §5.8 metadata OBUs. The framing layer retains the original bytes
//! even when the optional metadata interpretation reports a diagnostic.
use bytes::Bytes;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, InspectLabel, InspectReport, StructSchema, WireInspectWith,
    WireSchema,
};

mod scalability;
mod timecode;

pub use codec_video_metadata::RegisteredData;
pub use scalability::{
    ReservedScalabilityMode, Scalability, ScalabilityMode, ScalabilityStructure, SpatialDependency,
    SpatialDimensions, TemporalGroupEntry,
};
pub use timecode::{CountingType, ReservedCountingType, Timecode};

use crate::{
    errors::{Av1CodecError, Av1CodecResult},
    obu::{Av1Obu, Av1ObuType, trailing_bits},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::AV1,syntax="5.8.3",semantics="6.7.3")]
pub struct ContentLightLevel {
    #[wire(
        unit = "cd/m²",
        syntax = "5.8.3",
        semantics = "6.7.3",
        doc = "Maximum content light level."
    )]
    pub max_cll: u16,
    #[wire(
        unit = "cd/m²",
        syntax = "5.8.3",
        semantics = "6.7.3",
        doc = "Maximum of the frame-average light levels."
    )]
    pub max_fall: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::AV1,syntax="5.8.4",semantics="6.7.4")]
pub struct Primary {
    #[wire(
        unit = "1/65536",
        syntax = "5.8.4",
        semantics = "6.7.4",
        doc = "CIE 1931 x coordinate of this display primary."
    )]
    pub primary_chromaticity_x: u16,
    #[wire(
        unit = "1/65536",
        syntax = "5.8.4",
        semantics = "6.7.4",
        doc = "CIE 1931 y coordinate of this display primary."
    )]
    pub primary_chromaticity_y: u16,
}

/// Original fixed-point values. AV1 primaries are in RGB order. The
/// chromaticity and luminance scales differ from the H.26x SEI fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::AV1,syntax="5.8.4",semantics="6.7.4")]
pub struct MasteringDisplay {
    #[wire(
        rename = "primary",
        syntax = "5.8.4",
        semantics = "6.7.4",
        doc = "Chromaticity pair in primary order (0 red, 1 green, 2 blue)."
    )]
    pub primaries: [Primary; 3],
    #[wire(
        unit = "1/65536",
        syntax = "5.8.4",
        semantics = "6.7.4",
        doc = "CIE 1931 x coordinate of the display white point."
    )]
    pub white_point_chromaticity_x: u16,
    #[wire(
        unit = "1/65536",
        syntax = "5.8.4",
        semantics = "6.7.4",
        doc = "CIE 1931 y coordinate of the display white point."
    )]
    pub white_point_chromaticity_y: u16,
    #[wire(
        unit = "1/256 cd/m²",
        syntax = "5.8.4",
        semantics = "6.7.4",
        doc = "Maximum display luminance as an unsigned 24.8 fixed-point value."
    )]
    pub luminance_max: u32,
    #[wire(
        unit = "1/16384 cd/m²",
        syntax = "5.8.4",
        semantics = "6.7.4",
        doc = "Minimum display luminance as an unsigned 18.14 fixed-point value."
    )]
    pub luminance_min: u32,
}

// The type can be identified even if its payload cannot be expanded.
#[derive(InspectLabel)]
#[inspect(table = "av1.metadata_type", spec = media_standards::AV1, clause = "6.7.1")]
enum MetadataType {
    /// Content light level.
    #[inspect(value = 1, label = "METADATA_TYPE_HDR_CLL")]
    ContentLightLevel,
    /// Mastering display colour volume.
    #[inspect(value = 2, label = "METADATA_TYPE_HDR_MDCV")]
    MasteringDisplay,
    /// Scalability structure.
    #[inspect(value = 3, label = "METADATA_TYPE_SCALABILITY")]
    Scalability,
    /// User data registered under ITU-T T.35.
    #[inspect(value = 4, label = "METADATA_TYPE_ITUT_T35")]
    Registered,
    /// Timecode for the associated temporal unit.
    #[inspect(value = 5, label = "METADATA_TYPE_TIMECODE")]
    Timecode,
    /// Unregistered private metadata.
    #[inspect(range = 6..=31, status = private)]
    Private(u32),
    /// Code point reserved for AOM use.
    #[inspect(value = 0, range = 32..=4_294_967_295, status = reserved)]
    Reserved(u32),
}

impl From<u32> for MetadataType {
    fn from(value: u32) -> Self {
        match value {
            1 => Self::ContentLightLevel,
            2 => Self::MasteringDisplay,
            3 => Self::Scalability,
            4 => Self::Registered,
            5 => Self::Timecode,
            6..=31 => Self::Private(value),
            _ => Self::Reserved(value),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(
    name = "metadata_obu",
    spec = media_standards::AV1,
    syntax = "5.8",
    semantics = "6.7",
    doc = "Metadata OBU carrying a type discriminator, its type-specific data and trailing bits."
)]
#[wire_transient(
    metadata_type,
    values = MetadataType,
    syntax = "5.8.1",
    semantics = "6.7.1",
    doc = "LEB128 code selecting the metadata payload syntax."
)]
#[wire_scope(
    metadata_hdr_cll,
    syntax = "5.8.3",
    semantics = "6.7.3",
    doc = "Content light levels for the video sequence."
)]
#[wire_scope(
    metadata_hdr_mdcv,
    syntax = "5.8.4",
    semantics = "6.7.4",
    doc = "Colour volume of the mastering display."
)]
#[wire_scope(
    metadata_itut_t35,
    syntax = "5.8.2",
    semantics = "6.7.2",
    doc = "Registered ITU-T T.35 message bounded by the OBU trailing bits."
)]
#[wire_scope(
    registered_data,
    syntax = "5.8.2",
    semantics = "6.7.2",
    doc = "Country code and any provider-specific data inside the T.35 message."
)]
#[wire_opaque(
    itu_t_t35_payload_bytes,
    syntax = "5.8.2",
    semantics = "6.7.2",
    doc = "Remaining provider data before the OBU trailing bits."
)]
#[wire_opaque(
    uninterpreted_metadata,
    syntax = "5.8.1",
    semantics = "6.7.1",
    doc = "Payload after the metadata type, including any trailing bits whose position depends on the type."
)]
#[wire_scope(
    trailing_bits,
    direct_only,
    syntax = "5.3.4",
    semantics = "6.2.4",
    doc = "End marker and padding extending to the OBU boundary."
)]
#[wire_transient(
    trailing_one_bit,
    direct_only,
    syntax = "5.3.4",
    semantics = "6.2.4",
    doc = "One bit terminating the metadata payload."
)]
#[wire_transient(
    trailing_zero_bit,
    direct_only,
    syntax = "5.3.4",
    semantics = "6.2.4",
    doc = "Zero padding following the end marker."
)]
pub enum Av1Metadata {
    ContentLightLevel(ContentLightLevel),
    MasteringDisplay(MasteringDisplay),
    Scalability(Scalability),
    Registered(RegisteredData),
    Timecode(Timecode),
    Other(u32),
}

// T.35 carries whole bytes. Bound its reader before the final one bit
// and trailing zero bytes, including any zero bytes in the registered data.
#[derive(Clone, Copy)]
struct Trailing(usize);

impl Trailing {
    fn of(bytes: &[u8]) -> Self {
        Self(bytes.iter().rev().take_while(|&&v| v == 0).count() + 1)
    }
}

impl Av1Obu {
    /// Interpret a metadata payload on demand. Transport and frame assembly
    /// continue to operate on the original framed OBU.
    pub fn metadata(&self) -> Av1CodecResult<Option<Av1Metadata>> {
        if self.header.obu_type != Av1ObuType::Metadata {
            return Ok(None);
        }
        let mut c = ByteReader::from_bytes(self.payload.clone());
        Av1Metadata::decode_wire_with(&mut c, Trailing::of(&self.payload)).map(Some)
    }
}

pub(crate) fn inspect(payload: Bytes) -> InspectReport<Av1Metadata, Av1CodecError> {
    let trailing = Trailing::of(&payload);
    Av1Metadata::inspect_bytes_with(payload, trailing)
}

impl WireInspectWith<Trailing> for Av1Metadata {
    type Error = Av1CodecError;
    const SCHEMA: &'static StructSchema = &Av1Metadata::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, trailing: Trailing) -> Av1CodecResult<Self> {
        let f = Av1Metadata::F;
        let kind = c.try_map_uleb128_bounded(f.metadata_type, 8, |raw| {
            u32::try_from(raw).map_err(|_| Av1CodecError::InvalidMetadataType(raw))
        })?;
        let data = match MetadataType::from(kind) {
            MetadataType::ContentLightLevel => {
                c.scope(f.metadata_hdr_cll, |c| -> Av1CodecResult<_> {
                    let f = ContentLightLevel::F;
                    Ok(Self::ContentLightLevel(ContentLightLevel {
                        max_cll: c.u16_be(f.max_cll)?,
                        max_fall: c.u16_be(f.max_fall)?,
                    }))
                })?
            }
            MetadataType::MasteringDisplay => c
                .scope(f.metadata_hdr_mdcv, mastering_display)
                .map(Self::MasteringDisplay)?,
            MetadataType::Registered => {
                let len = c.remaining().saturating_sub(trailing.0);
                Self::Registered(c.sub_bytes(f.metadata_itut_t35, len, registered)?)
            }
            MetadataType::Scalability => {
                return c.msb_bits(Scalability::SCHEMA.root, c.remaining(), |b| {
                    let data = Scalability::read(b)?;
                    finish_bits(b)?;
                    Ok(Self::Scalability(data))
                });
            }
            MetadataType::Timecode => {
                // The stop bit may share a byte with time_offset_value.
                return c.msb_bits(Timecode::SCHEMA.root, c.remaining(), |b| {
                    let data = Timecode::read(b)?;
                    finish_bits(b)?;
                    Ok(Self::Timecode(data))
                });
            }
            MetadataType::Private(_) | MetadataType::Reserved(_) => {
                // The stop bit can share the last data byte. Keep the exact
                // boundary opaque, but never borrow a set bit from the type.
                if c.remaining() >= trailing.0 {
                    c.remaining_bytes(f.uninterpreted_metadata);
                    return Ok(Self::Other(kind));
                }
                // An empty or all-zero tail fails the common stop-bit check.
                Self::Other(kind)
            }
        };
        c.msb_bits(f.trailing_bits, c.remaining(), |b| {
            trailing_bits(b, f.trailing_one_bit, f.trailing_zero_bit)
        })?;
        Ok(data)
    }
}

fn finish_bits(b: &mut impl BitCursor) -> Av1CodecResult<()> {
    let f = Av1Metadata::F;
    b.scope(f.trailing_bits, |b| {
        trailing_bits(b, f.trailing_one_bit, f.trailing_zero_bit)
    })
}

fn mastering_display(c: &mut impl ByteCursor) -> Av1CodecResult<MasteringDisplay> {
    let f = MasteringDisplay::F;
    let mut primaries = [Primary {
        primary_chromaticity_x: 0,
        primary_chromaticity_y: 0,
    }; 3];
    for (index, primary) in primaries.iter_mut().enumerate() {
        *primary = c.scope_indexed(f.primaries, index as u32, |c| -> Av1CodecResult<_> {
            let p = Primary::F;
            Ok(Primary {
                primary_chromaticity_x: c.u16_be(p.primary_chromaticity_x)?,
                primary_chromaticity_y: c.u16_be(p.primary_chromaticity_y)?,
            })
        })?;
    }
    Ok(MasteringDisplay {
        primaries,
        white_point_chromaticity_x: c.u16_be(f.white_point_chromaticity_x)?,
        white_point_chromaticity_y: c.u16_be(f.white_point_chromaticity_y)?,
        luminance_max: c.u32_be(f.luminance_max)?,
        luminance_min: c.u32_be(f.luminance_min)?,
    })
}

fn registered(c: &mut impl ByteCursor) -> Av1CodecResult<RegisteredData> {
    let f = Av1Metadata::F;
    // Even the largest supported layout (three HDR windows with both
    // 25×25 grids) fits in 1 KiB. Unknown tails need no lookahead or copy.
    let data = c.msb_prefix::<1024, _, _, _, _>(f.registered_data, |b| {
        codec_video_metadata::registered(b)
    })?;
    if c.has_remaining() {
        c.remaining_bytes(f.itu_t_t35_payload_bytes);
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{av1c::Av1CodecConfigurationRecord, obu::Av1ObuStream};
    use wire_codec::{
        BitHit, BitPos, NodeStatus, SyntaxValue, WireDecode, WireEncode, WireInspect,
    };

    const CLL: &[u8] = &[0x2a, 6, 1, 3, 0xe8, 1, 0x90, 0x80];
    const MDCV: &[u8] = &[
        0x2a, 26, 2, 0xae, 0x14, 0x51, 0xec, 0x43, 0xd7, 0xb0, 0xa4, 0x26, 0x66, 0x0f, 0x5c, 0x50,
        0x0d, 0x54, 0x39, 0, 3, 0xe8, 0, 0, 0, 0, 2, 0x80,
    ];

    #[test]
    fn static_hdr_uses_av1_units_and_keeps_original_offsets_in_obu_streams_and_av1c() {
        for raw in [CLL, MDCV] {
            let obu = Av1Obu::decode_exact(raw).unwrap();
            let report = Av1Obu::inspect_slice(raw);
            assert_eq!(report.parsed.unwrap(), obu);
            let payload = inspect(obu.payload.clone());
            assert_eq!(obu.metadata().unwrap(), Some(payload.parsed.unwrap()));
            assert!(report.tree.diagnostics.is_empty() && !report.tree.is_partial());
            let mut offset = BitPos::new(0, 0);
            for n in &payload.tree.nodes {
                if payload.tree.nodes.iter().any(|c| c.parent == Some(n.id)) {
                    continue;
                }
                assert_eq!(n.span.start, offset, "{}", n.name());
                assert!(matches!(payload.tree.node_at_bit(offset), BitHit::Node(id) if id == n.id));
                offset = n.span.end;
            }
            assert_eq!(offset, BitPos::from_byte(raw.len() - 2));
            assert_eq!(obu.encode_to_bytes().unwrap().as_ref(), raw);
        }
        let cll = inspect(Bytes::from_static(&CLL[2..]));
        assert_eq!(
            cll.parsed.unwrap(),
            Av1Metadata::ContentLightLevel(ContentLightLevel {
                max_cll: 1000,
                max_fall: 400
            })
        );
        assert_eq!(
            cll.tree.find_by_path("max_fall").unwrap().role(),
            wire_codec::FieldRole::Stored
        );
        let mdcv = inspect(Bytes::from_static(&MDCV[2..]));
        let Av1Metadata::MasteringDisplay(display) = mdcv.parsed.unwrap() else {
            panic!()
        };
        assert_eq!(display.primaries[0].primary_chromaticity_x, 0xae14);
        assert_eq!(display.white_point_chromaticity_y, 0x5439);
        assert_eq!(
            mdcv.tree
                .find_by_path("primary[0].primary_chromaticity_x")
                .unwrap()
                .role(),
            wire_codec::FieldRole::Stored
        );
        let obus = Bytes::from([CLL, MDCV].concat());
        let stream = Av1ObuStream::inspect_bytes(obus.clone());
        assert!(stream.parsed.is_ok() && stream.tree.diagnostics.is_empty());
        let record = Av1CodecConfigurationRecord {
            config_obus: obus,
            ..Default::default()
        };
        let nested = Av1CodecConfigurationRecord::inspect_bytes(record.encode_to_bytes().unwrap());
        assert_eq!(nested.parsed.unwrap(), record);
        for (path, value, start, unit) in [
            ("max_cll", 1000, 3, "cd/m²"),
            ("max_fall", 400, 5, "cd/m²"),
            ("primary[1].primary_chromaticity_y", 45220, 17, "1/65536"),
            ("white_point_chromaticity_y", 21561, 25, "1/65536"),
            ("luminance_max", 256000, 27, "1/256 cd/m²"),
            ("luminance_min", 2, 31, "1/16384 cd/m²"),
        ] {
            for (tree, base) in [(&stream.tree, 0), (&nested.tree, 4)] {
                let node = tree.find_by_path(path).unwrap();
                assert_eq!(node.value, SyntaxValue::UInt(value));
                assert_eq!(node.unit(), Some(unit));
                let clause = if matches!(path, "max_cll" | "max_fall") {
                    "6.7.3"
                } else {
                    "6.7.4"
                };
                assert!(
                    node.semantics()
                        .refs()
                        .any(|r| r.spec == &media_standards::AV1 && r.clause == Some(clause))
                );
                assert_eq!(node.span.start, BitPos::from_byte(base + start));
                assert!(
                    matches!(tree.node_at_bit(node.span.start), BitHit::Node(id) if id == node.id)
                );
            }
        }
    }

    #[test]
    fn metadata_errors_cannot_change_framing_or_consume_the_next_obu() {
        for bytes in [CLL, MDCV] {
            for end in 2..bytes.len() {
                let mut bad = bytes[..end].to_vec();
                bad[1] = (end - 2) as u8;
                let framed = Av1Obu::decode_exact(&bad[..]).unwrap();
                assert!(framed.metadata().is_err(), "{end}");
                let report = inspect(framed.payload.clone());
                assert!(report.parsed.is_err());
                assert_eq!(report.tree.root().unwrap().status, NodeStatus::Truncated);
                bad.extend_from_slice(CLL);
                let bytes = Bytes::from(bad);
                let plain = Av1ObuStream::decode_exact(bytes.clone()).unwrap();
                let stream = Av1ObuStream::inspect_bytes(bytes);
                assert_eq!(stream.parsed.unwrap().info, plain.info);
                assert!(!stream.tree.diagnostics.is_empty());
                assert!(
                    stream
                        .tree
                        .diagnostics
                        .iter()
                        .all(|d| d.span.end <= BitPos::from_byte(end))
                );
                assert_eq!(
                    stream
                        .tree
                        .find_by_path("obu[1].metadata_obu.metadata_hdr_cll.max_cll")
                        .unwrap()
                        .span
                        .start,
                    BitPos::from_byte(end + 3)
                );
            }
        }
        let bad = inspect(Bytes::from_static(&[1, 0, 1, 0, 1, 0x81]));
        assert!(matches!(
            bad.parsed,
            Err(Av1CodecError::InvalidTrailingBits { .. })
        ));
        let BitHit::Node(id) = bad.tree.node_at_bit(BitPos::new(5, 7)) else {
            panic!("missing last padding bit")
        };
        let last = bad.tree.get(id).unwrap();
        assert_eq!(last.name(), "trailing_zero_bit");
        assert_eq!(last.status, NodeStatus::Invalid);
        let overflow = inspect(Bytes::from_static(&[0x80, 0x80, 0x80, 0x80, 0x10, 0x80]));
        assert!(matches!(
            overflow.parsed,
            Err(Av1CodecError::InvalidMetadataType(4294967296))
        ));
        let oversized_obu = Av1Obu::inspect_slice(&[0x2a, 0x80, 0x80, 0x80, 0x80, 0x10, 0x80]);
        assert!(matches!(
            oversized_obu.parsed,
            Err(Av1CodecError::InvalidObuSizeOverflow(4294967296))
        ));
        for (tree, path, start) in [
            (&overflow.tree, "metadata_type", 0),
            (&oversized_obu.tree, "obu_size", 1),
        ] {
            let field = tree.find_by_path(path).unwrap();
            assert_eq!(field.status, NodeStatus::Invalid, "{path}");
            assert_eq!(field.value, SyntaxValue::UInt(1 << 32));
            assert_eq!(field.span.byte_range(), start..start + 5);
            assert_eq!(
                tree.node_at_bit(BitPos::from_byte(start)),
                BitHit::Node(field.id)
            );
            assert!(
                tree.diagnostics
                    .iter()
                    .any(|d| d.node_id == field.id && d.span == field.span)
            );
        }
    }

    #[test]
    fn opaque_metadata_still_requires_a_stop_bit_before_the_next_obu() {
        for kind in [0, 6, 32] {
            for (tail, status) in [
                (&[][..], NodeStatus::Truncated),
                (&[0, 0][..], NodeStatus::Invalid),
            ] {
                let mut bytes = vec![0x2a, 1 + tail.len() as u8, kind];
                bytes.extend_from_slice(tail);
                let unit = Av1Obu::decode_exact(&bytes[..]).unwrap();
                let parsed = unit.metadata().unwrap_err();
                let payload = inspect(unit.payload);
                for error in [parsed, payload.parsed.unwrap_err()] {
                    match error {
                        Av1CodecError::Wire(wire_codec::WireCodecError::UnexpectedEof {
                            ..
                        }) => assert_eq!(status, NodeStatus::Truncated),
                        Av1CodecError::InvalidTrailingBits {
                            field: "trailing_one_bit",
                        } => assert_eq!(status, NodeStatus::Invalid),
                        other => panic!("unexpected opaque metadata error {other:?}"),
                    }
                }
                let node = payload.tree.find_by_path("trailing_one_bit").unwrap();
                assert_eq!(node.status, status);
                assert_eq!(node.span.start, BitPos::from_byte(1));
                assert!(
                    payload
                        .tree
                        .diagnostics
                        .iter()
                        .any(|d| d.node_id == node.id)
                );
                let end = bytes.len();
                bytes.extend_from_slice(CLL);
                let raw = Bytes::from(bytes);
                let plain = Av1ObuStream::decode_exact(raw.clone()).unwrap();
                let framed = Av1ObuStream::inspect_bytes(raw);
                assert_eq!(framed.parsed.unwrap().info, plain.info);
                let field = framed
                    .tree
                    .find_by_path("obu[0].metadata_obu.trailing_bits.trailing_one_bit")
                    .unwrap();
                assert_eq!(field.status, status);
                assert_eq!(field.span.start, BitPos::from_byte(3));
                assert!(
                    framed
                        .tree
                        .diagnostics
                        .iter()
                        .any(|d| d.node_id == field.id && d.span.end <= BitPos::from_byte(end))
                );
                assert_eq!(
                    framed
                        .tree
                        .find_by_path("obu[1].metadata_obu.metadata_hdr_cll.max_cll")
                        .unwrap()
                        .span
                        .start,
                    BitPos::from_byte(end + 3)
                );
            }
        }
        // The last data bit and the stop bit can share a byte.
        let raw = Bytes::from_static(&[6, 0x91, 0, 0]);
        let report = inspect(raw);
        assert_eq!(report.parsed.unwrap(), Av1Metadata::Other(6));
        assert_eq!(report.tree.coverage().opaque_ranges, 1);
        assert!(report.tree.diagnostics.is_empty());
    }

    #[test]
    fn metadata_type_is_identified_independently_of_payload_coverage() {
        use wire_codec::ValueStatus;

        for (code, label, status) in [
            (0, "Reserved", ValueStatus::Reserved),
            (6, "Private", ValueStatus::Private),
            (31, "Private", ValueStatus::Private),
            (32, "Reserved", ValueStatus::Reserved),
        ] {
            let report = inspect(Bytes::from(vec![code, 0x80]));
            assert_eq!(report.parsed.unwrap(), Av1Metadata::Other(code.into()));
            let info = report
                .tree
                .find_by_path("metadata_type")
                .unwrap()
                .value_info()
                .unwrap();
            assert_eq!((info.label, info.status), (label, status));
            assert_eq!(report.tree.coverage().opaque_ranges, 1);
        }
        for (raw, label) in [
            (CLL, "METADATA_TYPE_HDR_CLL"),
            (MDCV, "METADATA_TYPE_HDR_MDCV"),
            (&[0x2a, 3, 3, 0, 0x80], "METADATA_TYPE_SCALABILITY"),
            (&[0x2a, 4, 5, 0, 0, 1], "METADATA_TYPE_TIMECODE"),
        ] {
            let report = Av1Obu::inspect_slice(raw);
            assert!(report.parsed.is_ok() && !report.tree.is_partial());
            let info = report
                .tree
                .find_by_path("metadata_type")
                .unwrap()
                .value_info()
                .unwrap();
            assert_eq!(info.label, label);
        }
    }

    // Hand-packed OBU payloads. The explicit structure, full timestamp,
    // partial timestamps and 31-bit offset are also read by FFmpeg trace_headers.
    const LAYERS: &[u8] = &[
        3, 14, 0x78, 0, 40, 0, 24, 0, 80, 0, 48, 255, 0, 2, 0x19, 2, 0x2a, 1, 2, 0x80,
    ];
    const FULL: &[u8] = &[5, 0x0e, 3, 0xf5, 0xdd, 0x4b, 0xf8];
    const SHORT: &[u8] = &[5, 0x0a, 3, 0xfa, 2];
    const SHORT_ALL: &[u8] = &[5, 0x0a, 3, 0xfa, 0xf7, 0xa9, 0x7f];

    fn check_field(
        tree: &wire_codec::SyntaxTree,
        path: &str,
        start: usize,
        width: usize,
        value: u64,
    ) {
        let node = tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path}"));
        assert_eq!(node.value, SyntaxValue::UInt(value), "{path}");
        assert_eq!(node.span.start, BitPos::from_total_bits(0, start), "{path}");
        assert_eq!(
            node.span.end,
            BitPos::from_total_bits(0, start + width),
            "{path}"
        );
        assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
    }

    #[test]
    fn explicit_scalability_preserves_spatial_and_temporal_indices() {
        use crate::obu::{Av1SpatialId, Av1TemporalId};

        let report = inspect(Bytes::from_static(LAYERS));
        let Av1Metadata::Scalability(data) = report.parsed.unwrap() else {
            panic!()
        };
        assert_eq!(data.mode(), ScalabilityMode::Explicit);
        let layers = data.structure().unwrap();
        assert_eq!(layers.spatial_layers(), 2);
        let sizes = layers.dimensions().unwrap();
        assert_eq!(sizes[0].spatial_layer_max_width, 40);
        assert_eq!(sizes[1].spatial_layer_max_height, 48);
        assert_eq!(
            layers.dependencies().unwrap(),
            [
                SpatialDependency::Independent,
                SpatialDependency::Reference(Av1SpatialId::ZERO),
            ]
        );
        let group = layers.temporal_group().unwrap();
        assert_eq!(group.len(), 2);
        assert_eq!(group[0].temporal_group_temporal_id, Av1TemporalId::ZERO);
        assert!(group[0].temporal_group_temporal_switching_up_point_flag);
        assert!(group[0].temporal_group_spatial_switching_up_point_flag);
        assert_eq!(group[1].temporal_group_temporal_id.get(), 1);
        assert_eq!(group[1].reference_distances(), [1, 2]);
        check_field(
            &report.tree,
            "spatial_layer_dimensions[1].spatial_layer_max_height",
            72,
            16,
            48,
        );
        check_field(
            &report.tree,
            "spatial_layer_description[0].spatial_layer_ref_id",
            88,
            8,
            255,
        );
        check_field(
            &report.tree,
            "temporal_group[1].temporal_group_ref_cnt",
            133,
            3,
            2,
        );
        check_field(
            &report.tree,
            "temporal_group[1].reference[1].temporal_group_ref_pic_diff",
            144,
            8,
            2,
        );
        let field = report.tree.find_by_path("scalability_mode_idc").unwrap();
        assert_eq!(field.value_info().unwrap().label, "SCALABILITY_SS");
        assert_eq!(field.meaning.as_deref(), Some("SCALABILITY_SS"));
    }

    #[test]
    fn scalability_codes_and_optional_groups_do_not_invent_dependencies() {
        for code in 0..=u8::MAX {
            let mode = ScalabilityMode::from(code);
            assert_eq!(u8::from(mode), code);
            if mode == ScalabilityMode::Explicit {
                continue;
            }
            let report = inspect(Bytes::from(vec![3, code, 0x80]));
            let Av1Metadata::Scalability(data) = report.parsed.unwrap() else {
                panic!()
            };
            assert_eq!(data.mode(), mode);
            assert!(data.structure().is_none());
            let field = report.tree.find_by_path("scalability_mode_idc").unwrap();
            assert_eq!(
                field.meaning.as_deref(),
                Some(field.value_info().unwrap().label)
            );
            assert_eq!(
                field.value_info().unwrap().status == wire_codec::ValueStatus::Reserved,
                code >= 29
            );
            assert!(!report.tree.is_partial());
        }
        for (bytes, present) in [
            (&[3, 14, 0xc0, 0x80][..], false),
            (&[3, 14, 0xc8, 0, 0x80], true),
        ] {
            let Av1Metadata::Scalability(data) =
                inspect(Bytes::copy_from_slice(bytes)).parsed.unwrap()
            else {
                panic!()
            };
            let layers = data.structure().unwrap();
            assert_eq!(layers.spatial_layers(), 4);
            assert!(layers.dimensions().is_none() && layers.dependencies().is_none());
            assert_eq!(
                layers.temporal_group().map(<[_]>::len),
                present.then_some(0)
            );
        }
    }

    #[test]
    fn scalability_ignores_reserved_bits_without_hiding_following_fields() {
        let expected = inspect(Bytes::from_static(LAYERS)).parsed.unwrap();
        for bits in 1..=7 {
            let mut raw = LAYERS.to_vec();
            raw[2] |= bits;
            let report = inspect(raw.into());
            assert_eq!(report.parsed.unwrap(), expected);
            check_field(
                &report.tree,
                "scalability_structure_reserved_3bits",
                21,
                3,
                u64::from(bits),
            );
            check_field(
                &report.tree,
                "temporal_group[1].reference[1].temporal_group_ref_pic_diff",
                144,
                8,
                2,
            );
        }
        // A temporal unit can contain a hidden frame before the shown
        // frame of the same layer. Metadata alone cannot rule this out.
        assert!(
            inspect(Bytes::from_static(&[3, 14, 0x10, 0, 0x80]))
                .parsed
                .is_ok()
        );
    }

    #[test]
    fn timecode_retains_presence_flags_and_unsigned_offset_widths() {
        for code in 0..32 {
            assert_eq!(u8::from(CountingType::try_from(code).unwrap()), code);
        }
        assert!(CountingType::try_from(32).is_err());
        let timecode = |raw: &[u8]| {
            let report = inspect(Bytes::copy_from_slice(raw));
            let Av1Metadata::Timecode(data) = report.parsed.unwrap() else {
                panic!()
            };
            assert!(!report.tree.is_partial());
            data
        };
        let full = timecode(FULL);
        assert_eq!(full.counting_type, CountingType::Continuous);
        assert!(full.full_timestamp() && full.discontinuity_flag && !full.cnt_dropped_flag);
        assert_eq!(full.frame_number(), 7);
        assert_eq!(
            (full.hours(), full.minutes(), full.seconds()),
            (Some(21), Some(59), Some(58))
        );
        assert_eq!(full.offset(), Some((5, 31)));
        let tree = inspect(Bytes::from_static(FULL)).tree;
        check_field(&tree, "seconds_value", 25, 6, 58);
        check_field(&tree, "time_offset_value", 47, 5, 31);
        assert_eq!(
            tree.find_by_path("trailing_one_bit").unwrap().span.start,
            BitPos::new(6, 4)
        );
        assert!(tree.find_by_path("seconds_flag").is_none());
        let short = timecode(SHORT);
        assert_eq!(
            (short.hours(), short.minutes(), short.seconds()),
            (None, None, Some(58))
        );
        assert!(!short.full_timestamp() && short.offset().is_none());
        let tree = inspect(Bytes::from_static(SHORT)).tree;
        assert!(tree.find_by_path("minutes_flag").is_some());
        assert!(tree.find_by_path("hours_flag").is_none());
        assert!(tree.find_by_path("time_offset_value").is_none());
        let all = timecode(SHORT_ALL);
        assert!(!all.full_timestamp());
        assert_eq!(all.hours(), Some(21));
        assert_eq!(all.offset(), full.offset());
        assert_eq!(timecode(&[5, 0, 0, 1]).seconds(), None);
        assert_eq!(
            timecode(&[5, 0x0e, 3, 0xf5, 0xdd, 0x4a, 8]).offset(),
            Some((5, 0))
        );
        assert_eq!(
            timecode(&[5, 0x0e, 3, 0xf5, 0xdd, 0x7f, 255, 255, 255, 254]).offset(),
            Some((31, 0x7fff_ffff))
        );
    }

    #[test]
    fn bit_metadata_preserves_contiguous_ranges_on_every_split_and_cut() {
        use std::collections::VecDeque;
        use yams_diagnostics::Diagnostic;
        for bytes in [LAYERS, FULL, SHORT, SHORT_ALL, &[3, 0, 0x80]] {
            for cut in 0..=bytes.len() {
                let raw = &bytes[..cut];
                let report = inspect(Bytes::copy_from_slice(raw));
                for split in 0..=cut {
                    let mut parts = VecDeque::with_capacity(cut);
                    for &byte in raw[..split].iter().rev() {
                        parts.push_front(byte);
                    }
                    parts.extend(&raw[split..]);
                    let mut cursor = ByteReader::new(parts);
                    let parsed = Av1Metadata::decode_wire_with(&mut cursor, Trailing::of(raw));
                    match (&report.parsed, parsed) {
                        (Ok(a), Ok(b)) => {
                            assert_eq!(a, &b);
                            assert_eq!(cursor.remaining(), 0);
                        }
                        (Err(a), Err(b)) => assert_eq!(
                            a.diagnostic().unwrap().code(),
                            b.diagnostic().unwrap().code()
                        ),
                        other => panic!("split {split} cut {cut}: {other:?}"),
                    }
                }
                if cut < bytes.len() {
                    assert!(report.parsed.is_err(), "{cut}");
                    assert!(
                        report
                            .tree
                            .nodes
                            .iter()
                            .any(|n| n.status == NodeStatus::Truncated)
                    );
                    let stream = Bytes::from([&[0x2a, cut as u8][..], raw, CLL].concat());
                    let plain = Av1ObuStream::decode_exact(stream.clone()).unwrap();
                    let framed = Av1ObuStream::inspect_bytes(stream);
                    assert_eq!(framed.parsed.unwrap().info, plain.info);
                    assert!(!framed.tree.diagnostics.is_empty());
                    assert!(
                        framed
                            .tree
                            .diagnostics
                            .iter()
                            .all(|d| d.span.end <= BitPos::from_byte(cut + 2))
                    );
                    check_field(
                        &framed.tree,
                        "obu[1].metadata_obu.metadata_hdr_cll.max_cll",
                        (cut + 5) * 8,
                        16,
                        1000,
                    );
                    continue;
                }
                assert!(report.tree.diagnostics.is_empty() && !report.tree.is_partial());
                for parent in &report.tree.nodes {
                    let mut next = parent.span.start;
                    let mut any = false;
                    for child in report
                        .tree
                        .nodes
                        .iter()
                        .filter(|n| n.parent == Some(parent.id))
                    {
                        assert_eq!(child.span.start, next, "{}", child.name());
                        assert!(child.span.end <= parent.span.end);
                        next = child.span.end;
                        any = true;
                    }
                    if any {
                        assert_eq!(next, parent.span.end);
                    } else if parent.span.effective_bits != 0 {
                        assert_eq!(report.tree.node_at_bit(next), BitHit::Node(parent.id));
                    }
                }
            }
        }
    }

    #[test]
    fn malformed_metadata_is_attributed_to_the_exact_field() {
        for (raw, name, offset) in [
            (&[3, 14, 0x50, 1, 0, 0x80][..], "spatial_layer_ref_id", 24),
            (&[3, 14, 0x90, 255, 2, 0, 0x80], "spatial_layer_ref_id", 32),
            (&[3, 14, 0x10, 1, 0x80], "spatial_layer_ref_id", 24),
            (&[3, 14, 8, 1, 0x20, 0x80], "temporal_group_temporal_id", 32),
            (&[5, 0x0e, 3, 0xf9, 0xdd, 0x4b, 0xf8], "seconds_value", 25),
            (&[5, 0x0e, 3, 0xf5, 0xe5, 0x4b, 0xf8], "minutes_value", 31),
            (&[5, 0x0e, 3, 0xf5, 0xde, 0x0b, 0xf8], "hours_value", 37),
            (&[5, 0, 0, 0, 0, 0x40], "trailing_one_bit", 31),
            (&[3, 0, 0x81], "trailing_zero_bit", 23),
        ] {
            let report = inspect(Bytes::copy_from_slice(raw));
            let node = report
                .tree
                .nodes
                .iter()
                .find(|n| n.name() == name && n.status == NodeStatus::Invalid)
                .unwrap_or_else(|| panic!("{name}: {:?}", report.tree.diagnostics));
            assert_eq!(node.span.start, BitPos::from_total_bits(0, offset));
            assert!(report.parsed.is_err());
            assert!(
                report
                    .tree
                    .diagnostics
                    .iter()
                    .any(|d| d.node_id == node.id && d.span == node.span)
            );
            let obu = Av1Obu::decode_exact([&[0x2a, raw.len() as u8][..], raw].concat().as_slice())
                .unwrap();
            assert_eq!(
                obu.metadata().unwrap_err().to_string(),
                report.parsed.unwrap_err().to_string()
            );
        }
    }

    #[test]
    fn maximum_temporal_groups_are_bounded_and_tree_limits_do_not_change_framing() {
        // 255 groups, seven distances each. The payload size is 2045.
        let mut obu = vec![0x2a, 0xfd, 0x0f, 3, 14, 8, 255];
        for _ in 0..255 {
            obu.extend_from_slice(&[7, 1, 2, 3, 4, 5, 6, 7]);
        }
        obu.push(0x80);
        let unit = Av1Obu::decode_exact(obu.as_slice()).unwrap();
        let Some(Av1Metadata::Scalability(sc)) = unit.metadata().unwrap() else {
            panic!()
        };
        let entries = sc.structure().unwrap().temporal_group().unwrap();
        assert_eq!(entries.len(), 255);
        assert_eq!(entries[254].reference_distances().len(), 7);
        let single = Av1Obu::inspect_slice(&obu);
        assert!(single.parsed.is_ok() && !single.tree.is_partial());
        let count = wire_codec::SyntaxTree::MAX_NODES / single.tree.nodes.len() + 2;
        let raw = Bytes::from(obu.repeat(count));
        let plain = Av1ObuStream::decode_exact(raw.clone()).unwrap();
        let traced = Av1ObuStream::inspect_bytes(raw);
        assert_eq!(traced.parsed.unwrap().info, plain.info);
        assert!(traced.tree.output_budget_exhausted && traced.tree.is_partial());
        assert!(traced.tree.nodes.len() <= wire_codec::SyntaxTree::MAX_NODES);
    }

    #[test]
    fn registered_data_cannot_read_the_stop_bit_and_unknown_content_stays_visible() {
        // Extended LEB128 type, US provider 0x003c, application 4 but no version.
        let bad = inspect(Bytes::from_static(&[0x84, 0, 0xb5, 0, 0x3c, 0, 1, 4, 0x80]));
        assert!(bad.parsed.is_err());
        let version = bad.tree.find_by_path("application_version").unwrap();
        assert_eq!(version.status, NodeStatus::Truncated);
        assert_eq!(version.span.end, BitPos::from_byte(8));
        let raw = Bytes::from_static(&[4, 0xb5, 0, 0x3c, 0, 1, 4, 3, 0xcc, 0, 0x80, 0, 0]);
        let report = inspect(raw.clone());
        let Av1Metadata::Registered(data) = report.parsed.unwrap() else {
            panic!()
        };
        let codec_video_metadata::ProviderData::Cta(cta) = data.provider.unwrap().data else {
            panic!()
        };
        assert_eq!(
            cta.hdr10_plus,
            Some(codec_video_metadata::hdr10plus::Application4::Future {
                application_version: 3
            })
        );
        assert!(report.tree.diagnostics.is_empty() && report.tree.coverage().root_ok);
        assert_eq!(report.tree.coverage().opaque_ranges, 1);
        let tail = report.tree.find_by_path("itu_t_t35_payload_bytes").unwrap();
        assert_eq!(&raw[tail.span.byte_range()], &[0xcc, 0]);
        assert_eq!(
            report
                .tree
                .find_by_path("trailing_one_bit")
                .unwrap()
                .span
                .start,
            BitPos::from_byte(10)
        );
        let other = inspect(Bytes::from_static(&[0x85, 1, 0x45, 0x20]));
        assert_eq!(other.parsed.unwrap(), Av1Metadata::Other(133));
        assert_eq!(
            other
                .tree
                .find_by_path("uninterpreted_metadata")
                .unwrap()
                .span
                .byte_range(),
            2..4
        );
    }
}
