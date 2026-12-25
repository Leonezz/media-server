//! AV1 §5.8 metadata OBUs. The framing layer retains the original bytes
//! even when the optional metadata interpretation reports a diagnostic.
use tokio_util::bytes::Bytes;
use wire_codec::{
    ByteCursor, ByteReader, InspectReport, StructSchema, WireInspectWith, WireSchema,
};

pub use codec_video_metadata::RegisteredData;

use crate::{
    errors::{Av1CodecError, Av1CodecResult},
    obu::{Av1Obu, Av1ObuType, trailing_bits},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Av1Metadata {
    ContentLightLevel { max_cll: u16, max_fall: u16 },
    MasteringDisplay(MasteringDisplay),
    Registered(RegisteredData),
    Other(u32),
}

/// Original fixed-point values. AV1 primaries are in RGB order. The
/// chromaticity and luminance scales differ from the H.26x SEI fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MasteringDisplay {
    pub primaries: [(u16, u16); 3],
    pub white_point: (u16, u16),
    pub luminance_max: u32,
    pub luminance_min: u32,
}

#[derive(WireSchema)]
#[wire(
    name = "metadata_obu",
    spec = media_standards::AV1,
    syntax = "5.8",
    semantics = "6.7",
    doc = "Metadata OBU carrying a type discriminator, its type-specific data and trailing bits."
)]
#[wire_transient(
    metadata_type,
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
#[wire_transient(
    max_cll,
    unit = "cd/m²",
    syntax = "5.8.3",
    semantics = "6.7.3",
    doc = "Maximum content light level."
)]
#[wire_transient(
    max_fall,
    unit = "cd/m²",
    syntax = "5.8.3",
    semantics = "6.7.3",
    doc = "Maximum of the frame-average light levels."
)]
#[wire_scope(
    metadata_hdr_mdcv,
    syntax = "5.8.4",
    semantics = "6.7.4",
    doc = "Colour volume of the mastering display."
)]
#[wire_scope(
    primary,
    syntax = "5.8.4",
    semantics = "6.7.4",
    doc = "Chromaticity pair in primary order (0 red, 1 green, 2 blue)."
)]
#[wire_transient(
    primary_chromaticity_x,
    unit = "1/65536",
    syntax = "5.8.4",
    semantics = "6.7.4",
    doc = "CIE 1931 x coordinate of this display primary."
)]
#[wire_transient(
    primary_chromaticity_y,
    unit = "1/65536",
    syntax = "5.8.4",
    semantics = "6.7.4",
    doc = "CIE 1931 y coordinate of this display primary."
)]
#[wire_transient(
    white_point_chromaticity_x,
    unit = "1/65536",
    syntax = "5.8.4",
    semantics = "6.7.4",
    doc = "CIE 1931 x coordinate of the display white point."
)]
#[wire_transient(
    white_point_chromaticity_y,
    unit = "1/65536",
    syntax = "5.8.4",
    semantics = "6.7.4",
    doc = "CIE 1931 y coordinate of the display white point."
)]
#[wire_transient(
    luminance_max,
    unit = "1/256 cd/m²",
    syntax = "5.8.4",
    semantics = "6.7.4",
    doc = "Maximum display luminance as an unsigned 24.8 fixed-point value."
)]
#[wire_transient(
    luminance_min,
    unit = "1/16384 cd/m²",
    syntax = "5.8.4",
    semantics = "6.7.4",
    doc = "Minimum display luminance as an unsigned 18.14 fixed-point value."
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
struct Metadata;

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
    const SCHEMA: &'static StructSchema = &Metadata::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, trailing: Trailing) -> Av1CodecResult<Self> {
        let f = Metadata::F;
        let raw = c.uleb128_bounded(f.metadata_type, 8)?;
        let kind = u32::try_from(raw).map_err(|_| Av1CodecError::InvalidMetadataType(raw))?;
        let data = match kind {
            1 => c.scope(f.metadata_hdr_cll, |c| -> Av1CodecResult<_> {
                Ok(Self::ContentLightLevel {
                    max_cll: c.u16_be(f.max_cll)?,
                    max_fall: c.u16_be(f.max_fall)?,
                })
            })?,
            2 => c
                .scope(f.metadata_hdr_mdcv, mastering_display)
                .map(Self::MasteringDisplay)?,
            4 => {
                let len = c.remaining().saturating_sub(trailing.0);
                Self::Registered(c.sub_bytes(f.metadata_itut_t35, len, registered)?)
            }
            _ => {
                // Other metadata types can end mid-byte. Without that syntax,
                // the boundary between data and trailing bits is unknown.
                c.remaining_bytes(f.uninterpreted_metadata);
                return Ok(Self::Other(kind));
            }
        };
        c.msb_bits(f.trailing_bits, c.remaining(), |b| {
            trailing_bits(b, f.trailing_one_bit, f.trailing_zero_bit)
        })?;
        Ok(data)
    }
}

fn mastering_display(c: &mut impl ByteCursor) -> Av1CodecResult<MasteringDisplay> {
    let f = Metadata::F;
    let mut primaries = [(0, 0); 3];
    for (index, primary) in primaries.iter_mut().enumerate() {
        *primary = c.scope_indexed(f.primary, index as u32, |c| -> Av1CodecResult<_> {
            Ok((
                c.u16_be(f.primary_chromaticity_x)?,
                c.u16_be(f.primary_chromaticity_y)?,
            ))
        })?;
    }
    Ok(MasteringDisplay {
        primaries,
        white_point: (
            c.u16_be(f.white_point_chromaticity_x)?,
            c.u16_be(f.white_point_chromaticity_y)?,
        ),
        luminance_max: c.u32_be(f.luminance_max)?,
        luminance_min: c.u32_be(f.luminance_min)?,
    })
}

fn registered(c: &mut impl ByteCursor) -> Av1CodecResult<RegisteredData> {
    let f = Metadata::F;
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
        assert!(!overflow.tree.diagnostics.is_empty());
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
        assert_eq!(
            report.parsed.unwrap(),
            Av1Metadata::Registered(RegisteredData::Other)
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
