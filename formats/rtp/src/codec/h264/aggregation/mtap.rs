//! @see: RFC 6184 5.7.2. Multi-Time Aggregation Packets (MTAPs)

use codec_h264::nalu::NalUnit;
use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireSchema,
};

use crate::codec::h264::{errors::RtpH264Error, util};

#[derive(Debug)]
pub struct MtapNalUnit<T: Into<u32>> {
    pub nal_unit: NalUnit,
    pub timestamp_offset: T,
    pub decode_order_number_diff: u8,
}

impl<T: Into<u32>> From<(NalUnit, u8, T)> for MtapNalUnit<T> {
    fn from((nal_unit, decode_order_number_diff, timestamp_offset): (NalUnit, u8, T)) -> Self {
        Self {
            nal_unit,
            timestamp_offset,
            decode_order_number_diff,
        }
    }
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
#[wire_transient(
    nal_size,
    doc = "RFC 6184 counts only the NAL unit in bytes. YAMS also counts the one-byte DOND and two-byte timestamp offset."
)]
#[wire_transient(
    don_diff,
    doc = "8-bit decoding order number difference (DOND) added modulo 65536 to decode_order_number_base for this unit."
)]
#[wire_transient(
    ts_offset,
    doc = "16-bit unsigned RTP timestamp offset added to the RTP header timestamp for this unit."
)]
#[wire_transient(
    nal_header,
    doc = "First octet of the NAL unit, carrying the forbidden bit, reference priority and unit type."
)]
#[wire_transient(
    nal_unit,
    doc = "NAL payload after the header byte. YAMS reads nal_size minus four bytes for MTAP16."
)]
pub struct Mtap16Format {
    /// Decoding order number of the first NAL unit in decoding order, used as the base for each MTAP16 delta.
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
        let nal_units = util::read_aggregated_mtap16_nal_units(
            cursor,
            f.nal_size,
            f.don_diff,
            f.ts_offset,
            f.nal_header,
            f.nal_unit,
        )?
        .into_iter()
        .map(MtapNalUnit::from)
        .collect();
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
        writer.write_u16_be(self.decode_order_number_base);
        for nalu in &self.nal_units {
            util::write_aggregated_mtap16_nal_unit(
                writer,
                &nalu.nal_unit,
                nalu.decode_order_number_diff,
                nalu.timestamp_offset,
            )?;
        }
        Ok(())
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
#[wire_transient(
    nal_size,
    doc = "RFC 6184 counts only the NAL unit in bytes. YAMS also counts the one-byte DOND and three-byte timestamp offset."
)]
#[wire_transient(
    don_diff,
    doc = "8-bit decoding order number difference (DOND) added modulo 65536 to decode_order_number_base for this unit."
)]
#[wire_transient(
    ts_offset,
    doc = "24-bit unsigned RTP timestamp offset added to the RTP header timestamp for this unit."
)]
#[wire_transient(
    nal_header,
    doc = "First octet of the NAL unit, carrying the forbidden bit, reference priority and unit type."
)]
#[wire_transient(
    nal_unit,
    doc = "NAL payload after the header byte. YAMS reads nal_size minus five bytes for MTAP24."
)]
pub struct Mtap24Format {
    /// Decoding order number of the first NAL unit in decoding order, used as the base for each MTAP24 delta.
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
        let nal_units = util::read_aggregated_mtap24_nal_units(
            cursor,
            f.nal_size,
            f.don_diff,
            f.ts_offset,
            f.nal_header,
            f.nal_unit,
        )?
        .into_iter()
        .map(MtapNalUnit::from)
        .collect();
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
        writer.write_u16_be(self.decode_order_number_base);
        for nalu in &self.nal_units {
            util::write_aggregated_mtap24_nal_unit(
                writer,
                &nalu.nal_unit,
                nalu.decode_order_number_diff,
                nalu.timestamp_offset,
            )?;
        }
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
