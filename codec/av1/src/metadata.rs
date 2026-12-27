//! AV1 §5.8 metadata OBUs. The framing layer retains the original bytes
//! even when the optional metadata interpretation reports a diagnostic.
use bytes::Bytes;
use wire_codec::{
    ByteCursor, ByteReader, InspectLabel, InspectReport, StructSchema, WireInspectWith, WireSchema,
};

pub use codec_video_metadata::RegisteredData;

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
    Registered(RegisteredData),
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
            MetadataType::Timecode
            | MetadataType::Scalability
            | MetadataType::Private(_)
            | MetadataType::Reserved(_) => {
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
    fn dolby_vision_uses_physical_emdf_offsets_without_hevc_unescaping() {
        // dolby_vision 3.5.0 profile81_config, inline mapping, no DM.
        // The payload naturally contains 00 00 03, all of which are data.
        let raw = [
            0x2a, 0x39, 0x04, 0xb5, 0x00, 0x3b, 0x00, 0x00, 0x08, 0x00, 0x37, 0xcd, 0x08, 0x25,
            0x20, 0x80, 0x90, 0x84, 0x06, 0x13, 0x65, 0x04, 0xf0, 0x03, 0xff, 0x80, 0x1f, 0xfc,
            0x00, 0xff, 0xfd, 0x00, 0x00, 0x00, 0x80, 0x00, 0x00, 0x68, 0x00, 0x00, 0x04, 0x00,
            0x00, 0x03, 0x40, 0x00, 0x00, 0x20, 0x00, 0x00, 0x0a, 0x62, 0x06, 0xa4, 0xa8, 0x00,
            0x20, 0x07, 0x80,
        ];
        let unit = Av1Obu::decode_exact(&raw[..]).unwrap();
        let report = inspect(unit.payload.clone());
        let value = unit.metadata().unwrap().unwrap();
        assert_eq!(report.parsed.unwrap(), value);
        let Av1Metadata::Registered(data) = value else {
            panic!()
        };
        let codec_video_metadata::ProviderData::Dolby(dolby) = data.provider.unwrap().data else {
            panic!()
        };
        let codec_video_metadata::dovi::Rpu::Vdr(vdr) = dolby.dolby_vision.unwrap().rpu else {
            panic!()
        };
        assert_eq!(vdr.rpu_data_crc32, 0xa6206a4a);
        assert!(report.tree.ebsp_escapes.is_empty() && report.tree.diagnostics.is_empty());
        for (field, byte, bit) in [
            ("rpu_type", 12, 4),
            ("rpu_data_crc32", 48, 4),
            ("rpu_terminator", 52, 4),
            ("next_payload_id", 53, 4),
            ("trailing_one_bit", 56, 0),
        ] {
            let node = report.tree.find_by_path(field).unwrap();
            assert_eq!(node.span.start, BitPos::new(byte, bit), "{field}");
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
        }
        let embedded = Av1Obu::inspect_slice(&raw);
        assert_eq!(embedded.parsed.unwrap(), unit);
        let crc = embedded.tree.find_by_path("rpu_data_crc32").unwrap();
        assert_eq!(crc.span.start, BitPos::new(50, 4));
        assert_eq!(crc.value, SyntaxValue::UInt(0xa6206a4a));
        assert_eq!(
            embedded.tree.node_at_bit(crc.span.start),
            BitHit::Node(crc.id)
        );
        let mut bad = raw;
        bad[51] ^= 1;
        let framed = Av1Obu::decode_exact(&bad[..]).unwrap();
        let embedded = Av1Obu::inspect_slice(&bad);
        assert_eq!(embedded.parsed.unwrap(), framed);
        assert!(framed.metadata().is_err());
        let invalid = inspect(framed.payload);
        let crc = invalid.tree.find_by_path("rpu_data_crc32").unwrap();
        assert_eq!(crc.status, NodeStatus::Invalid);
        assert_eq!(invalid.tree.diagnostics[0].span, crc.span);
        assert!(invalid.tree.find_by_path("next_payload_id").is_none());
    }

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
        for kind in [0, 3, 5, 6, 32] {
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
        let raw = Bytes::from_static(&[5, 0x91, 0, 0]);
        let report = inspect(raw);
        assert_eq!(report.parsed.unwrap(), Av1Metadata::Other(5));
        assert_eq!(report.tree.coverage().opaque_ranges, 1);
        assert!(report.tree.diagnostics.is_empty());
    }

    #[test]
    fn metadata_type_is_identified_independently_of_payload_coverage() {
        use wire_codec::ValueStatus;

        for (code, label, status) in [
            (0, "Reserved", ValueStatus::Reserved),
            (3, "METADATA_TYPE_SCALABILITY", ValueStatus::Assigned),
            (5, "METADATA_TYPE_TIMECODE", ValueStatus::Assigned),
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
