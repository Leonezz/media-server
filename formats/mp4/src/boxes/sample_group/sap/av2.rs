//! AV2-ISOBMFF §3.3.6. These interpretations require an AV2 sample entry.

use bytes::Buf;
use codec_av2::obu::GLOBAL_XLAYER_ID;
use wire_codec::{
    BitCursor, BitInspect, ByteCursor, ByteReader, ByteWriter, MsbBitReader, StructSchema,
    WireDecode, WireEncode, WireInspect, WireSchema,
};

use super::{METHOD_BITS, SapGroupParameter, TARGET_BITS};
use crate::{
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
};

const ALL: u8 = 0;
const LAYER: u8 = 1;
const OPERATING_POINT: u8 = 2;
const XLAYER_BITS: u32 = 5;
const MLAYER_BITS: u32 = 8;
const OPS_ID_BITS: u32 = 4;
const OP_INDEX_BITS: u32 = 3;
// AV2 §5.2.2. The OBU header can name MAX_NUM_MLAYERS embedded layers.
const MAX_NUM_MLAYERS: u8 = 8;

fn invalid(field: &'static str, reason: &'static str) -> Mp4FormatError {
    Mp4FormatError::InvalidField {
        box_type: FourCC::SBGP,
        field,
        reason: reason.into(),
    }
}

fn check_xlayer(x: u8) -> Mp4FormatResult<()> {
    if x > GLOBAL_XLAYER_ID {
        return Err(invalid("xlayer_id", "extended layer exceeds five bits"));
    }
    Ok(())
}

fn identifier<T: BitInspect<Error = Mp4FormatError>>(raw: u32) -> Mp4FormatResult<T> {
    if raw >= 1 << TARGET_BITS {
        return Err(invalid("target_layers", "identifier exceeds 28 bits"));
    }
    let bytes = (raw << METHOD_BITS).to_be_bytes();
    T::decode_traced_bits(&mut MsbBitReader::new(&bytes))
}

/// A layer identifier. Temporal layers are outside this mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "av2_layer_identifier", spec = media_standards::AV2_ISOBMFF_20261221, syntax = "3.3.6")]
pub struct Av2LayerIdentifier {
    /// Upper bits carried intact without assigning a layer meaning.
    #[wire(domain = Opaque)]
    upper_bits: u16,
    /// Extended layer or GLOBAL_XLAYER_ID for all extended layers.
    #[wire(domain = Identifier)]
    xlayer_id: u8,
    /// Embedded layer or ALL_MLAYERS within each selected extended layer.
    #[wire(domain = Identifier)]
    mlayer_id: u8,
}

impl Av2LayerIdentifier {
    pub const ALL_MLAYERS: u8 = u8::MAX;

    pub fn try_new(xlayer_id: u8, mlayer_id: u8) -> Mp4FormatResult<Self> {
        check_xlayer(xlayer_id)?;
        Ok(Self {
            upper_bits: 0,
            xlayer_id,
            mlayer_id: Self::check_mlayer(mlayer_id)?,
        })
    }

    pub const fn upper_bits(self) -> u16 {
        self.upper_bits
    }

    pub const fn xlayer_id(self) -> u8 {
        self.xlayer_id
    }

    pub const fn mlayer_id(self) -> u8 {
        self.mlayer_id
    }

    fn check_mlayer(id: u8) -> Mp4FormatResult<u8> {
        if id >= MAX_NUM_MLAYERS && id != Self::ALL_MLAYERS {
            return Err(invalid(
                "mlayer_id",
                "expected an AV2 embedded layer or all layers",
            ));
        }
        Ok(id)
    }
}

impl BitInspect for Av2LayerIdentifier {
    type Error = Mp4FormatError;

    fn decode_traced_bits<B: BitCursor>(b: &mut B) -> Mp4FormatResult<Self> {
        let f = Self::F;
        Ok(Self {
            upper_bits: b.u16_bits(f.upper_bits, TARGET_BITS - XLAYER_BITS - MLAYER_BITS)?,
            xlayer_id: b.u8_bits(f.xlayer_id, XLAYER_BITS)?,
            mlayer_id: b.try_map_bits(f.mlayer_id, MLAYER_BITS, |v| Self::check_mlayer(v as u8))?,
        })
    }
}

impl TryFrom<u32> for Av2LayerIdentifier {
    type Error = Mp4FormatError;

    fn try_from(raw: u32) -> Mp4FormatResult<Self> {
        identifier(raw)
    }
}

impl From<Av2LayerIdentifier> for u32 {
    fn from(id: Av2LayerIdentifier) -> Self {
        let prefix = (u32::from(id.upper_bits) << XLAYER_BITS) | u32::from(id.xlayer_id);
        (prefix << MLAYER_BITS) | u32::from(id.mlayer_id)
    }
}

/// A reconstruction point identifier naming one or all points of an OPS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "av2_reconstruction_point_identifier", spec = media_standards::AV2_ISOBMFF_20261221, syntax = "3.3.6")]
pub struct Av2OperatingPointIdentifier {
    /// Upper bits carried intact without assigning a point meaning.
    #[wire(domain = Opaque)]
    upper_bits: u16,
    /// Extended layer identifier, including the global value.
    #[wire(domain = Identifier)]
    xlayer_id: u8,
    /// Operating point set identifier in the indicated scope.
    #[wire(domain = Identifier)]
    ops_id: u8,
    /// Zero-based point index or ALL_POINTS for every point of the set.
    #[wire(domain = Identifier)]
    op_index: u8,
}

impl Av2OperatingPointIdentifier {
    pub const ALL_POINTS: u8 = (1 << OP_INDEX_BITS) - 1;

    pub fn try_new(xlayer_id: u8, ops_id: u8, op_index: u8) -> Mp4FormatResult<Self> {
        check_xlayer(xlayer_id)?;
        if ops_id >= 1 << OPS_ID_BITS {
            return Err(invalid("ops_id", "operating point set exceeds four bits"));
        }
        if op_index > Self::ALL_POINTS {
            return Err(invalid(
                "op_index",
                "operating point index exceeds three bits",
            ));
        }
        Ok(Self {
            upper_bits: 0,
            xlayer_id,
            ops_id,
            op_index,
        })
    }

    pub const fn upper_bits(self) -> u16 {
        self.upper_bits
    }

    pub const fn xlayer_id(self) -> u8 {
        self.xlayer_id
    }

    pub const fn ops_id(self) -> u8 {
        self.ops_id
    }

    pub const fn op_index(self) -> u8 {
        self.op_index
    }
}

impl BitInspect for Av2OperatingPointIdentifier {
    type Error = Mp4FormatError;

    fn decode_traced_bits<B: BitCursor>(b: &mut B) -> Mp4FormatResult<Self> {
        let f = Self::F;
        Ok(Self {
            upper_bits: b.u16_bits(
                f.upper_bits,
                TARGET_BITS - XLAYER_BITS - OPS_ID_BITS - OP_INDEX_BITS,
            )?,
            xlayer_id: b.u8_bits(f.xlayer_id, XLAYER_BITS)?,
            ops_id: b.u8_bits(f.ops_id, OPS_ID_BITS)?,
            op_index: b.u8_bits(f.op_index, OP_INDEX_BITS)?,
        })
    }
}

impl TryFrom<u32> for Av2OperatingPointIdentifier {
    type Error = Mp4FormatError;

    fn try_from(raw: u32) -> Mp4FormatResult<Self> {
        identifier(raw)
    }
}

impl From<Av2OperatingPointIdentifier> for u32 {
    fn from(id: Av2OperatingPointIdentifier) -> Self {
        let x = (u32::from(id.upper_bits) << XLAYER_BITS) | u32::from(id.xlayer_id);
        let set = (x << OPS_ID_BITS) | u32::from(id.ops_id);
        (set << OP_INDEX_BITS) | u32::from(id.op_index)
    }
}

/// Explicit AV2 interpretation of the four-byte SAP grouping parameter.
/// Actual layer and operating point presence depends on each sample.
/// This decoder requires one of the three known methods. Use
/// [`SapGroupParameter::av2_target`] to distinguish an unknown method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(variant_scopes, name = "av2_sap_target", spec = media_standards::AV2_ISOBMFF_20261221, syntax = "3.3.6")]
#[wire_scope(grouping_type_parameter, spec = media_standards::ISO_14496_12_2026, syntax = "10.6.1", doc = "Target identifier followed by its interpretation method.")]
pub enum Av2SapTarget {
    /// Every layer in this track.
    #[wire(skip)]
    AllLayers,
    /// One layer-identifying integer.
    Layer(Av2LayerIdentifier),
    /// One reconstruction point-identifying integer.
    OperatingPoint(Av2OperatingPointIdentifier),
}

impl Av2SapTarget {
    fn read<B: BitCursor>(b: &mut B, method: u8) -> Mp4FormatResult<Option<Self>> {
        let f = Self::F;
        let common = SapGroupParameter::F;
        let target = match method {
            LAYER => Some(Self::Layer(
                b.scope(f.layer, Av2LayerIdentifier::decode_traced_bits)?,
            )),
            OPERATING_POINT => Some(Self::OperatingPoint(b.scope(
                f.operating_point,
                Av2OperatingPointIdentifier::decode_traced_bits,
            )?)),
            _ => {
                b.u32_bits(common.target_layers, TARGET_BITS)?;
                (method == ALL).then_some(Self::AllLayers)
            }
        };
        b.u8_bits(common.layer_id_method_idc, METHOD_BITS)?;
        Ok(target)
    }
}

impl SapGroupParameter {
    /// Interpret this parameter only after binding to an AV2 sample entry.
    /// Other methods remain in the original generic parameter.
    pub fn av2_target(self) -> Mp4FormatResult<Option<Av2SapTarget>> {
        let bytes = u32::from(self).to_be_bytes();
        Av2SapTarget::read(&mut MsbBitReader::new(&bytes), self.layer_id_method_idc())
    }
}

impl From<Av2SapTarget> for SapGroupParameter {
    fn from(target: Av2SapTarget) -> Self {
        let (target_layers, layer_id_method_idc) = match target {
            Av2SapTarget::AllLayers => (0, ALL),
            Av2SapTarget::Layer(id) => (id.into(), LAYER),
            Av2SapTarget::OperatingPoint(id) => (id.into(), OPERATING_POINT),
        };
        Self {
            target_layers,
            layer_id_method_idc,
        }
    }
}

impl WireInspect for Av2SapTarget {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Mp4FormatResult<Self> {
        // Dispatch on the trailing method before consuming its leading target.
        let mut word = [0; 4];
        c.peek_up_to(&mut word);
        let method = SapGroupParameter::from(u32::from_be_bytes(word)).layer_id_method_idc();
        c.msb_fields::<4, _, _, _, _>(Self::F.grouping_type_parameter, |b| {
            Self::read(b, method)?.ok_or_else(|| {
                b.field_error(
                    SapGroupParameter::F.layer_id_method_idc,
                    invalid("layer_id_method_idc", "unsupported AV2 SAP method"),
                )
            })
        })
    }
}

impl WireDecode for Av2SapTarget {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Mp4FormatResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for Av2SapTarget {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Mp4FormatResult<()> {
        writer.write_u32_be(SapGroupParameter::from(*self).canonical_word());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boxes::{CompactSampleToGroupBox, SampleGroupMapping, SampleToGroupBox};
    use std::collections::VecDeque;
    use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxValue};

    #[test]
    fn av2_wire_ranges_keep_the_upper_bits_and_the_trailing_method() {
        use Av2SapTarget as Target;
        let layer = Av2LayerIdentifier::try_from(0x0aab_3507).unwrap();
        assert_eq!(
            (layer.upper_bits(), layer.xlayer_id(), layer.mlayer_id()),
            (0x5559, 21, 7)
        );
        let op = Av2OperatingPointIdentifier::try_from(0x0dea_d5d5).unwrap();
        assert_eq!(
            (op.upper_bits(), op.xlayer_id(), op.ops_id(), op.op_index()),
            (0xdead, 11, 10, 5)
        );
        for (word, expected, fields) in [
            (
                0xaab3_5071u32,
                Target::Layer(layer),
                &[
                    ("layer.upper_bits", 0, 15, 0x5559),
                    ("layer.xlayer_id", 15, 20, 21),
                    ("layer.mlayer_id", 20, 28, 7),
                    ("layer_id_method_idc", 28, 32, 1),
                ][..],
            ),
            (
                0xdead_5d52,
                Target::OperatingPoint(op),
                &[
                    ("operating_point.upper_bits", 0, 16, 0xdead),
                    ("operating_point.xlayer_id", 16, 21, 11),
                    ("operating_point.ops_id", 21, 25, 10),
                    ("operating_point.op_index", 25, 28, 5),
                    ("layer_id_method_idc", 28, 32, 2),
                ][..],
            ),
        ] {
            let bytes = word.to_be_bytes();
            let report = Target::inspect_slice(&bytes);
            assert_eq!(report.parsed.unwrap(), expected);
            assert_eq!(Target::decode_exact(&bytes[..]).unwrap(), expected);
            assert_eq!(
                SapGroupParameter::from(word).av2_target().unwrap(),
                Some(expected)
            );
            assert_eq!(u32::from(SapGroupParameter::from(expected)), word);
            assert_eq!(expected.encode_to_vec().unwrap(), bytes);
            let mut trailing = bytes.to_vec();
            trailing.push(0);
            assert!(Target::inspect_slice(&trailing).parsed.is_err());
            assert!(Target::decode_exact(&trailing[..]).is_err());
            let tree = report.tree;
            assert!(tree.diagnostics.is_empty());
            for &(name, start, end, value) in fields {
                let path = format!("grouping_type_parameter.{name}");
                let node = tree
                    .find_by_path(&path)
                    .unwrap_or_else(|| panic!("{path} missing in {tree}"));
                assert_eq!(node.value, SyntaxValue::UInt(value));
                assert_eq!(node.span.start, BitPos::from_total_bits(0, start));
                assert_eq!(node.span.end, BitPos::from_total_bits(0, end));
                assert_eq!(node.status, NodeStatus::Ok);
                let (spec, clause) = if name == "layer_id_method_idc" {
                    (&media_standards::ISO_14496_12_2026, "10.6.1")
                } else {
                    (&media_standards::AV2_ISOBMFF_20261221, "3.3.6")
                };
                assert!(
                    node.semantics()
                        .refs()
                        .any(|r| r.spec == spec && r.clause == Some(clause))
                );
                for bit in start..end {
                    assert_eq!(
                        tree.node_at_bit(BitPos::from_total_bits(0, bit)),
                        BitHit::Node(node.id)
                    );
                }
            }
            for n in 0..4 {
                let short = &bytes[..n];
                let report = Target::inspect_slice(short);
                assert_eq!(
                    report.parsed.unwrap_err().to_string(),
                    Target::decode_exact(short).unwrap_err().to_string()
                );
                let node = report.tree.find_by_path("grouping_type_parameter").unwrap();
                assert_eq!(node.status, NodeStatus::Truncated);
                assert_eq!(node.span.byte_range(), 0..n);
                let mut split = VecDeque::with_capacity(4);
                split.resize(4 - n, 0);
                split.extend(&bytes[..n]);
                split.drain(..4 - n);
                split.extend(&bytes[n..]);
                assert_eq!(Target::decode_exact(split).unwrap(), expected);
            }
        }
    }

    #[test]
    fn av2_identifiers_check_domains_and_wildcards_without_aliasing() {
        use Av2LayerIdentifier as Layer;
        use Av2OperatingPointIdentifier as Point;
        for x in 0..=GLOBAL_XLAYER_ID {
            for m in (0..8).chain([Layer::ALL_MLAYERS]) {
                let value = Layer::try_new(x, m).unwrap();
                assert_eq!(Layer::try_from(u32::from(value)).unwrap(), value);
            }
            for set in 0..16 {
                for index in 0..=Point::ALL_POINTS {
                    let value = Point::try_new(x, set, index).unwrap();
                    assert_eq!(Point::try_from(u32::from(value)).unwrap(), value);
                }
            }
        }
        assert_eq!(u32::from(Layer::try_new(31, 255).unwrap()), 0x1fff);
        assert_eq!(u32::from(Point::try_new(31, 15, 7).unwrap()), 0x0fff);
        assert!(Layer::try_new(32, 0).is_err());
        assert!(Point::try_new(32, 0, 0).is_err());
        assert!(Point::try_new(0, 16, 0).is_err());
        assert!(Point::try_new(0, 0, 8).is_err());
        assert!(Layer::try_from(1 << 28).is_err());
        assert!(Point::try_from(1 << 28).is_err());
        for m in 8..=254 {
            assert!(Layer::try_new(0, m).is_err());
            assert!(Layer::try_from(u32::from(m)).is_err());
        }
        for word in [0xffff_fff1u32, 0xffff_fff2] {
            let target = SapGroupParameter::from(word).av2_target().unwrap().unwrap();
            assert_eq!(target.encode_to_vec().unwrap(), word.to_be_bytes());
        }
    }

    #[test]
    fn sap_bindings_preserve_the_raw_target_even_when_av2_rejects_it() {
        let runs = &b"\x01\0\0\0sap \x00\x00\x00\x81\0\0\0\0"[..];
        let compact = &b"\0\0\0\x40sap \x00\x00\x00\x81\0\0\0\x01\x11\x10"[..];
        for (mapping, bytes) in [
            (
                SampleGroupMapping::Runs(SampleToGroupBox::decode_exact(runs).unwrap()),
                runs,
            ),
            (
                SampleGroupMapping::Compact(
                    CompactSampleToGroupBox::decode_exact(compact).unwrap(),
                ),
                compact,
            ),
        ] {
            for word in [0xaab3_5071u32, 0xdead_5d52] {
                let mut raw = bytes.to_vec();
                raw[8..12].copy_from_slice(&word.to_be_bytes());
                let valid = match mapping {
                    SampleGroupMapping::Runs(_) => {
                        SampleGroupMapping::Runs(SampleToGroupBox::decode_exact(&raw[..]).unwrap())
                    }
                    SampleGroupMapping::Compact(_) => SampleGroupMapping::Compact(
                        CompactSampleToGroupBox::decode_exact(&raw[..]).unwrap(),
                    ),
                };
                let target = valid
                    .sap_parameter()
                    .unwrap()
                    .av2_target()
                    .unwrap()
                    .unwrap();
                assert_eq!(target.encode_to_vec().unwrap(), raw[8..12]);
                assert_eq!(&valid.encode_box(false).unwrap()[8..], raw);
            }
            let param = mapping.sap_parameter().unwrap();
            assert_eq!(param.target_layers(), 8);
            assert_eq!(&mapping.encode_box(false).unwrap()[8..], bytes);
            let raw = &bytes[8..12];
            let report = Av2SapTarget::inspect_slice(raw);
            let plain = Av2SapTarget::decode_exact(raw).unwrap_err();
            assert_eq!(report.parsed.unwrap_err().to_string(), plain.to_string());
            assert_eq!(
                param.av2_target().unwrap_err().to_string(),
                plain.to_string()
            );
            let node = report
                .tree
                .find_by_path("grouping_type_parameter.layer.mlayer_id")
                .unwrap();
            assert_eq!(node.value, SyntaxValue::UInt(8));
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(node.span.start, BitPos::from_total_bits(0, 20));
            assert_eq!(node.span.end, BitPos::from_total_bits(0, 28));
            assert!(
                report
                    .tree
                    .diagnostics
                    .iter()
                    .any(|d| d.node_id == node.id && d.span == node.span)
            );
        }
    }

    #[test]
    fn only_the_known_methods_have_av2_targets() {
        let all = SapGroupParameter::from(0xffff_fff0);
        assert_eq!(all.av2_target().unwrap(), Some(Av2SapTarget::AllLayers));
        assert_eq!(u32::from(all), 0xffff_fff0);
        let report = Av2SapTarget::inspect_slice(&u32::from(all).to_be_bytes());
        assert_eq!(report.parsed.unwrap(), Av2SapTarget::AllLayers);
        let raw = report
            .tree
            .find_by_path("grouping_type_parameter.target_layers")
            .unwrap();
        assert_eq!(raw.value, SyntaxValue::UInt(0x0fff_ffff));
        assert_eq!(raw.span.start, BitPos::from_total_bits(0, 0));
        assert_eq!(raw.span.end, BitPos::from_total_bits(0, 28));
        assert_eq!(Av2SapTarget::AllLayers.encode_to_vec().unwrap(), [0; 4]);
        for method in 3..=15 {
            let word = 0xdead_5d50u32 | method;
            let param = SapGroupParameter::from(word);
            assert_eq!(param.av2_target().unwrap(), None);
            assert_eq!(u32::from(param), word);
            let report = Av2SapTarget::inspect_slice(&word.to_be_bytes());
            assert!(report.parsed.is_err());
            let node = report
                .tree
                .find_by_path("grouping_type_parameter.layer_id_method_idc")
                .unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(node.span.start, BitPos::from_total_bits(0, 28));
            assert_eq!(node.span.end, BitPos::from_total_bits(0, 32));
        }
    }
}
