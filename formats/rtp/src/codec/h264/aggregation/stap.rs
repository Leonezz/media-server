use bytes::Buf;
use codec_h264::nalu::NalUnit;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireSchema,
};

use crate::codec::h264::errors::RtpH264Error;

// @see: RFC 6184 5.7.1. Single-Time Aggregation Packet (STAP) Figure 7
/// ```text
///  0                   1                   2                   3
///  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                         RTP Header                            |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |STAP-A NAL HDR |        NALU 1 Size            |   NALU 1 HDR  |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                        NALU 1 Data                            |
/// :                                                               :
/// +               +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |               |            NALU 2 Size        |  NALU 2 HDR   |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                        NALU 2 Data                            |
/// :                                                               :
/// |                               +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                               :...OPTIONAL RTP padding        |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// ```
#[derive(Debug, WireSchema)]
#[wire(name = "rtp_h264_stap_a", spec = media_standards::RFC6184, syntax = "5.7.1")]
#[wire_scope(
    entry,
    doc = "One length-prefixed NAL unit sharing the RTP timestamp of the aggregation packet."
)]
#[wire_transient(
    nal_size,
    quantity = PayloadBytes,
    unit = "bytes",
    doc = "Nonzero byte length of this NAL unit including its header, encoded as a 16-bit integer."
)]
#[wire_transient(
    nal_header,
    domain = Bitmask,
    doc = "NAL header packing the forbidden bit, two reference priority bits and five unit type bits."
)]
#[wire_transient(
    nal_unit,
    domain = Opaque,
    doc = "Remaining bytes of the aggregated NAL unit after its 1-byte header (nal_size - 1 bytes)."
)]
pub struct StapAFormat {
    #[wire(skip)]
    pub nal_units: Vec<NalUnit>,
}

impl StapAFormat {
    pub fn encoded_len(&self) -> usize {
        self.nal_units.iter().map(|cur| 2 + cur.encoded_len()).sum()
    }
}

impl WireInspect for StapAFormat {
    type Error = RtpH264Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let nal_units = super::read_units(cursor, f.entry, f.nal_size, |c, body_len| {
            super::read_nal(c, f.nal_header, f.nal_unit, body_len)
        })?;
        Ok(Self { nal_units })
    }
}

impl WireDecode for StapAFormat {
    type Error = RtpH264Error;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for StapAFormat {
    type Error = RtpH264Error;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        super::write_units(writer, None, &self.nal_units, |unit| unit, |_, _| Ok(()))
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

// @see: Figure 8
/// ```text
///  0                   1                   2                   3
///  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                         RTP Header                            |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |STAP-B NAL HDR |            DON                |  NALU 1 Size  |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |  NALU 1 Size  |  NALU 1 HDR   |          NALU 1 Data          |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+                               +
/// :                                                               :
/// +               +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |               |           NALU 2 Size         |  NALU 2 HDR   |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                       NALU 2 Data                             |
/// :                                                               :
/// |                               +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                               :...OPTIONAL RTP padding        |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// ```
#[derive(Debug, WireSchema)]
#[wire(name = "rtp_h264_stap_b", spec = media_standards::RFC6184, syntax = "5.7.1")]
#[wire_scope(
    entry,
    doc = "One length-prefixed NAL unit sharing the RTP timestamp of the aggregation packet."
)]
#[wire_transient(
    nal_size,
    quantity = PayloadBytes,
    unit = "bytes",
    doc = "Nonzero byte length of this NAL unit including its header, encoded as a 16-bit integer."
)]
#[wire_transient(
    nal_header,
    domain = Bitmask,
    doc = "NAL header packing the forbidden bit, two reference priority bits and five unit type bits."
)]
#[wire_transient(
    nal_unit,
    domain = Opaque,
    doc = "Remaining bytes of the aggregated NAL unit after its 1-byte header (nal_size - 1 bytes)."
)]
pub struct StapBFormat {
    /// 16-bit decoding order number (DON) of the first aggregated NAL unit. Subsequent units increment DON modulo 65536.
    #[wire(domain = Numeric)]
    pub decode_order_number: u16,
    #[wire(skip)]
    pub nal_units: Vec<NalUnit>,
}

impl StapBFormat {
    pub fn encoded_len(&self) -> usize {
        2 + self
            .nal_units
            .iter()
            .map(|cur| 2 + cur.encoded_len())
            .sum::<usize>()
    }
}

impl WireInspect for StapBFormat {
    type Error = RtpH264Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let decode_order_number = cursor.u16_be(f.decode_order_number)?;
        let nal_units = super::read_units(cursor, f.entry, f.nal_size, |c, body_len| {
            super::read_nal(c, f.nal_header, f.nal_unit, body_len)
        })?;
        Ok(Self {
            decode_order_number,
            nal_units,
        })
    }
}

impl WireDecode for StapBFormat {
    type Error = RtpH264Error;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for StapBFormat {
    type Error = RtpH264Error;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        super::write_units(
            writer,
            Some(self.decode_order_number),
            &self.nal_units,
            |unit| unit,
            |_, _| Ok(()),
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
    use crate::codec::h264::RtpH264NalUnit;

    #[test]
    fn stap_packets_share_nal_sizes_including_header_only_units() {
        for (kind, raw, prefix) in [
            ("stap_a", &[0x18, 0, 1, 0x0a, 0, 2, 9, 0xf0][..], 1),
            (
                "stap_b",
                &[0x19, 0xff, 0xff, 0, 1, 0x0a, 0, 2, 9, 0xf0][..],
                3,
            ),
        ] {
            let report = RtpH264NalUnit::inspect_slice(raw);
            assert_eq!(report.parsed.unwrap().encode_to_vec().unwrap(), raw);
            let size = report
                .tree
                .find_by_path(&format!("aggregated.{kind}.entry[1].nal_size"))
                .unwrap();
            assert_eq!(size.span.byte_range(), prefix + 3..prefix + 5);
            for end in [prefix, prefix + 1, raw.len() - 1] {
                assert!(RtpH264NalUnit::decode_exact(&raw[..end]).is_err());
                assert!(RtpH264NalUnit::inspect_slice(&raw[..end]).parsed.is_err());
            }
            let mut invalid = raw.to_vec();
            invalid[prefix + 1] = 0;
            assert!(RtpH264NalUnit::decode_exact(&invalid[..]).is_err());
        }
    }
}
