//! @see: RFC 6184 5.7.2. Multi-Time Aggregation Packets (MTAPs)

use bytes::Buf;
use codec_h264::nalu::NalUnit;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireSchema,
};

use crate::codec::h264::errors::RtpH264Error;

#[derive(Debug)]
pub struct MtapNalUnit<T: Into<u32>> {
    pub nal_unit: NalUnit,
    pub timestamp_offset: T,
    pub decode_order_number_diff: u8,
}

// @see: Figure 12. An RTP packet including a multi-time aggregation packet of type MTAP16 containing two multi-time aggregation units
/// ```text
///  0                   1                   2                   3
///  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                         RTP Header                            |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |MTAP16 NAL HDR |  decoding order number base   |  NALU 1 Size  |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |  NALU 1 Size  |  NALU 1 DOND  |        NALU 1 TS offset       |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |   NALU 1 HDR  |                  NALU 1 DATA                  |
/// +-+-+-+-+-+-+-+-+                                               +
/// :                                                               :
/// +               +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |               |           NALU 2 SIZE         |  NALU 2 DOND  |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// | NALU 2 TS offset              |  NALU 2 HDR   |  NALU 2 DATA  |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+               |
/// :                                                               :
/// |                               +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                               :...OPTIONAL RTP padding        |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// ```
#[derive(Debug, WireSchema)]
#[wire(name = "rtp_h264_mtap16", spec = media_standards::RFC6184, syntax = "5.7.2")]
#[wire_scope(
    entry,
    doc = "One multi-time aggregation unit with decoding order, timestamp offset and a length-prefixed NAL unit."
)]
#[wire_transient(
    nal_size,
    quantity = PayloadBytes,
    unit = "bytes",
    doc = "Byte length of the NAL unit, including its header and excluding DOND and the timestamp offset."
)]
#[wire_transient(
    don_diff,
    domain = Numeric,
    doc = "8-bit decoding order number difference (DOND) added modulo 65536 to decode_order_number_base for this unit."
)]
#[wire_transient(
    ts_offset,
    domain = Numeric,
    doc = "16-bit unsigned RTP timestamp offset added to the RTP header timestamp for this unit."
)]
#[wire_transient(
    nal_header,
    domain = Bitmask,
    doc = "First octet of the NAL unit, carrying the forbidden bit, reference priority and unit type."
)]
#[wire_transient(
    nal_unit,
    domain = Opaque,
    doc = "The nal_size - 1 bytes of encapsulated payload following the NAL header."
)]
pub struct Mtap16Format {
    /// Decoding order number of the first NAL unit in decoding order, used as the base for each MTAP16 delta.
    #[wire(domain = Numeric)]
    pub decode_order_number_base: u16,
    #[wire(skip)]
    pub nal_units: Vec<MtapNalUnit<u16>>,
}

impl Mtap16Format {
    pub fn encoded_len(&self) -> usize {
        2 + self
            .nal_units
            .iter()
            .map(|cur| 2 + 1 + 2 + cur.nal_unit.encoded_len())
            .sum::<usize>()
    }
}

impl WireInspect for Mtap16Format {
    type Error = RtpH264Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let decode_order_number_base = cursor.u16_be(f.decode_order_number_base)?;
        let nal_units = super::read_units(cursor, f.entry, f.nal_size, |c, body_len| {
            Ok(MtapNalUnit {
                decode_order_number_diff: c.u8(f.don_diff)?,
                timestamp_offset: c.u16_be(f.ts_offset)?,
                nal_unit: super::read_nal(c, f.nal_header, f.nal_unit, body_len)?,
            })
        })?;
        Ok(Self {
            decode_order_number_base,
            nal_units,
        })
    }
}

impl WireDecode for Mtap16Format {
    type Error = RtpH264Error;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for Mtap16Format {
    type Error = RtpH264Error;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        super::write_units(
            writer,
            Some(self.decode_order_number_base),
            &self.nal_units,
            |unit| &unit.nal_unit,
            |w, unit| {
                w.write_u8(unit.decode_order_number_diff);
                w.write_u16_be(unit.timestamp_offset);
                Ok(())
            },
        )
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

// @see: Figure 13. An RTP packet including a multi-time aggregation packet of type MTAP24 containing two multi-time aggregation units
/// ```text
///  0                   1                   2                   3
///  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                         RTP Header                            |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |MTAP24 NAL HDR |  decoding order number base   |  NALU 1 Size  |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |  NALU 1 Size  |  NALU 1 DOND  |        NALU 1 TS offset       |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |NALU 1 TS offs |   NALU 1 HDR  |           NALU 1 DATA         |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+                               +
/// :                                                               :
/// +               +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |               |           NALU 2 SIZE         |  NALU 2 DOND  |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// | NALU 2 TS offset                              |   NALU 2 HDR  |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// | NALU 2 DATA                                                   |
/// :                                                               :
/// |                               +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                               :...OPTIONAL RTP padding        |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// ```
#[derive(Debug, WireSchema)]
#[wire(name = "rtp_h264_mtap24", spec = media_standards::RFC6184, syntax = "5.7.2")]
#[wire_scope(
    entry,
    doc = "One multi-time aggregation unit with decoding order, timestamp offset and a length-prefixed NAL unit."
)]
#[wire_transient(
    nal_size,
    quantity = PayloadBytes,
    unit = "bytes",
    doc = "Byte length of the NAL unit, including its header and excluding DOND and the timestamp offset."
)]
#[wire_transient(
    don_diff,
    domain = Numeric,
    doc = "8-bit decoding order number difference (DOND) added modulo 65536 to decode_order_number_base for this unit."
)]
#[wire_transient(
    ts_offset,
    domain = Numeric,
    doc = "24-bit unsigned RTP timestamp offset added to the RTP header timestamp for this unit."
)]
#[wire_transient(
    nal_header,
    domain = Bitmask,
    doc = "First octet of the NAL unit, carrying the forbidden bit, reference priority and unit type."
)]
#[wire_transient(
    nal_unit,
    domain = Opaque,
    doc = "The nal_size - 1 bytes of encapsulated payload following the NAL header."
)]
pub struct Mtap24Format {
    /// Decoding order number of the first NAL unit in decoding order, used as the base for each MTAP24 delta.
    #[wire(domain = Numeric)]
    pub decode_order_number_base: u16,
    #[wire(skip)]
    pub nal_units: Vec<MtapNalUnit<u32>>,
}

impl Mtap24Format {
    pub fn encoded_len(&self) -> usize {
        2 + self
            .nal_units
            .iter()
            .map(|cur| 2 + 1 + 3 + cur.nal_unit.encoded_len())
            .sum::<usize>()
    }
}

impl WireInspect for Mtap24Format {
    type Error = RtpH264Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let decode_order_number_base = cursor.u16_be(f.decode_order_number_base)?;
        let nal_units = super::read_units(cursor, f.entry, f.nal_size, |c, body_len| {
            Ok(MtapNalUnit {
                decode_order_number_diff: c.u8(f.don_diff)?,
                timestamp_offset: c.u24_be(f.ts_offset)?,
                nal_unit: super::read_nal(c, f.nal_header, f.nal_unit, body_len)?,
            })
        })?;
        Ok(Self {
            decode_order_number_base,
            nal_units,
        })
    }
}

impl WireDecode for Mtap24Format {
    type Error = RtpH264Error;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for Mtap24Format {
    type Error = RtpH264Error;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        super::write_units(
            writer,
            Some(self.decode_order_number_base),
            &self.nal_units,
            |unit| &unit.nal_unit,
            |w, unit| {
                w.write_u8(unit.decode_order_number_diff);
                w.write_u24_be(unit.timestamp_offset)?;
                Ok(())
            },
        )
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::h264::{RtpH264NalUnit, aggregation::AggregatedPayload};
    use bytes::{Bytes, BytesMut};
    use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxValue, WireCodecError};

    // RFC 6184 §5.7.2, Figures 12 and 13. Each size starts at the NAL header,
    // after DOND and the timestamp offset. The first unit has a two-byte EBSP.
    const MTAP16: &[u8] = &[
        0x1a, 0xff, 0xff, 0, 3, 0, 0, 0, 0x0c, 0xff, 0x80, 0, 2, 1, 0xfe, 0xdc, 0x09, 0xf0,
    ];
    const MTAP24: &[u8] = &[
        0x1b, 0xff, 0xff, 0, 3, 0, 0, 0, 0, 0x0c, 0xff, 0x80, 0, 2, 1, 0xfe, 0xdc, 0xba, 0x09, 0xf0,
    ];

    #[test]
    fn mtap_sizes_count_only_the_nal_header_and_ebsp() {
        for (raw, kind, second, offset) in [
            (MTAP16, "mtap16", 11, 0xfedc_u32),
            (MTAP24, "mtap24", 12, 0xfedcba),
        ] {
            let plain = RtpH264NalUnit::decode_exact(raw).unwrap();
            assert_eq!(plain.encoded_len(), raw.len());
            assert_eq!(plain.encode_to_vec().unwrap(), raw);
            for split in 0..=raw.len() {
                let mut parts = std::collections::VecDeque::with_capacity(raw.len());
                parts.resize(parts.capacity() - split, 0);
                parts.extend(&raw[..split]);
                parts.drain(..parts.len() - split);
                parts.extend(&raw[split..]);
                assert_eq!(
                    RtpH264NalUnit::decode_exact(parts)
                        .unwrap()
                        .encode_to_vec()
                        .unwrap(),
                    raw
                );
            }
            let report = RtpH264NalUnit::inspect_slice(raw);
            let packet = report.parsed.unwrap();
            assert_eq!(packet.encode_to_vec().unwrap(), raw);
            let RtpH264NalUnit::Aggregated(aggregate) = packet else {
                panic!()
            };
            let (dond, ts, nal) = match aggregate.payload {
                AggregatedPayload::Mtap16(p) => {
                    let [first, last] = p.nal_units.as_slice() else {
                        panic!()
                    };
                    assert_eq!(&first.nal_unit.body[..], &[0xff, 0x80]);
                    (
                        last.decode_order_number_diff,
                        u32::from(last.timestamp_offset),
                        last.nal_unit.clone(),
                    )
                }
                AggregatedPayload::Mtap24(p) => {
                    let [first, last] = p.nal_units.as_slice() else {
                        panic!()
                    };
                    assert_eq!(&first.nal_unit.body[..], &[0xff, 0x80]);
                    (
                        last.decode_order_number_diff,
                        last.timestamp_offset,
                        last.nal_unit.clone(),
                    )
                }
                _ => panic!(),
            };
            assert_eq!((dond, ts), (1, offset));
            assert_eq!(nal.encode_to_vec().unwrap(), [9, 0xf0]);
            let tree = report.tree;
            let base = format!("aggregated.{kind}.entry");
            for (index, start, end, size) in [(0, 3, second, 3), (1, second, raw.len(), 2)] {
                let path = format!("{base}[{index}]");
                let item = tree.find_by_path(&path).unwrap();
                assert_eq!(item.span.byte_range(), start..end);
                let field = tree.find_by_path(&format!("{path}.nal_size")).unwrap();
                assert_eq!(field.value, SyntaxValue::UInt(size));
                assert_eq!(field.span.byte_range(), start..start + 2);
                assert_eq!(
                    tree.node_at_bit(BitPos::new(start as u32, 7)),
                    BitHit::Node(field.id)
                );
                assert_eq!(
                    field.semantics().refs().next().unwrap().citation(),
                    "RFC 6184 §5.7.2"
                );
                let mut next = start;
                for name in [
                    "nal_size",
                    "don_diff",
                    "ts_offset",
                    "nal_header",
                    "nal_unit",
                ] {
                    let n = tree.find_by_path(&format!("{path}.{name}")).unwrap();
                    assert_eq!(n.span.byte_range().start, next);
                    next = n.span.byte_range().end;
                }
                assert_eq!(next, end);
            }
        }
    }

    #[test]
    fn mtap_rejects_empty_or_incomplete_units_at_the_offending_field() {
        for (raw, kind, second, overhead) in [(MTAP16, "mtap16", 11, 3), (MTAP24, "mtap24", 12, 4)]
        {
            for end in 0..raw.len() {
                let prefix = &raw[..end];
                let mut reader = ByteReader::new(prefix);
                let result = RtpH264NalUnit::decode(&mut reader);
                let (report, rest) = RtpH264NalUnit::inspect_prefix(Bytes::copy_from_slice(prefix));
                assert_eq!(result.is_ok(), end == second, "{kind} at {end}");
                assert_eq!(report.parsed.is_ok(), result.is_ok());
                assert_eq!(rest.len(), reader.remaining());
                if end == second + 1 {
                    let path = format!("aggregated.{kind}.entry[1].nal_size");
                    let n = report.tree.find_by_path(&path).unwrap();
                    assert_eq!(n.status, NodeStatus::Truncated);
                    assert_eq!(n.span.byte_range(), second..end);
                    assert_eq!(rest.as_ref(), &[0]);
                }
            }
            let mut invalid = raw.to_vec();
            invalid[second + 1] = 0;
            assert!(RtpH264NalUnit::decode_exact(&invalid[..]).is_err());
            let report = RtpH264NalUnit::inspect_slice(&invalid);
            assert!(report.parsed.is_err());
            let path = format!("aggregated.{kind}.entry[1].nal_size");
            let n = report.tree.find_by_path(&path).unwrap();
            assert_eq!(n.value, SyntaxValue::UInt(0));
            assert_eq!(n.status, NodeStatus::Invalid);
            assert_eq!(n.span.byte_range(), second..second + 2);
            invalid[second + 1] = 2 + overhead;
            let report = RtpH264NalUnit::inspect_slice(&invalid);
            assert!(report.parsed.is_err());
            let path = format!("aggregated.{kind}.entry[1].nal_unit");
            assert_eq!(
                report.tree.find_by_path(&path).unwrap().status,
                NodeStatus::Truncated
            );
        }
    }

    #[test]
    fn empty_aggregation_and_unrepresentable_timestamp_leave_no_header() {
        for raw in [MTAP16, MTAP24] {
            let RtpH264NalUnit::Aggregated(mut packet) = RtpH264NalUnit::decode_exact(raw).unwrap()
            else {
                panic!()
            };
            let mut out = BytesMut::from(&[0x55][..]);
            if let AggregatedPayload::Mtap24(ref mut body) = packet.payload {
                body.nal_units[1].timestamp_offset = 0x100_0000;
                assert!(packet.encode(&mut ByteWriter::new(&mut out)).is_err());
                assert_eq!(out[..], [0x55]);
            }
            match &mut packet.payload {
                AggregatedPayload::Mtap16(body) => body.nal_units.clear(),
                AggregatedPayload::Mtap24(body) => body.nal_units.clear(),
                _ => unreachable!(),
            }
            assert!(packet.encode(&mut ByteWriter::new(&mut out)).is_err());
            assert_eq!(out[..], [0x55]);
        }
    }

    #[test]
    fn mtap_write_checks_each_size_and_rolls_back_the_packet() {
        for raw in [MTAP16, MTAP24] {
            let mut packet = RtpH264NalUnit::decode_exact(raw).unwrap();
            for len in [65535, 65536] {
                let RtpH264NalUnit::Aggregated(aggregate) = &mut packet else {
                    panic!()
                };
                let unit = match &mut aggregate.payload {
                    AggregatedPayload::Mtap16(p) => &mut p.nal_units[1].nal_unit,
                    AggregatedPayload::Mtap24(p) => &mut p.nal_units[1].nal_unit,
                    _ => panic!(),
                };
                unit.body = Bytes::from(vec![0x55; len - 1]);
                let mut dst = BytesMut::from(&[0xa5][..]);
                let result = packet.encode(&mut ByteWriter::new(&mut dst));
                if len == 65535 {
                    result.unwrap();
                    assert_eq!(dst.len(), packet.encoded_len() + 1);
                    let start = if raw == MTAP16 { 11 } else { 12 };
                    assert_eq!(&dst[1 + start..1 + start + 2], &[0xff, 0xff]);
                    assert!(RtpH264NalUnit::decode_exact(&dst[1..]).is_ok());
                } else {
                    assert!(matches!(
                        result,
                        Err(RtpH264Error::Wire(WireCodecError::LengthOverflow {
                            value: 65536,
                            max: 65535
                        }))
                    ));
                    assert_eq!(&dst[..], &[0xa5]);
                }
            }
        }
    }
}
