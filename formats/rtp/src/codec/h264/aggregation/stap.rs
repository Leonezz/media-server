use codec_h264::nalu::NalUnit;
use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireSchema,
};

use crate::codec::h264::{errors::RtpH264Error, util};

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
#[wire_transient(
    nal_size,
    doc = "Nonzero byte length of this NAL unit including its header, encoded as a 16-bit integer."
)]
#[wire_transient(
    nal_header,
    doc = "First byte (1-byte H.264 NAL unit header) of an aggregated NAL unit sharing the packet RTP timestamp."
)]
#[wire_transient(
    nal_unit,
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
        let nal_units =
            util::read_aggregated_trivial_nal_units(cursor, f.nal_size, f.nal_header, f.nal_unit)?;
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
        for nalu in &self.nal_units {
            util::write_aggregated_stap_nal_unit(writer, nalu)?;
        }
        Ok(())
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
#[wire_transient(
    nal_size,
    doc = "Nonzero byte length of this NAL unit including its header, encoded as a 16-bit integer."
)]
#[wire_transient(
    nal_header,
    doc = "First byte (1-byte H.264 NAL unit header) of an aggregated NAL unit sharing the packet RTP timestamp."
)]
#[wire_transient(
    nal_unit,
    doc = "Remaining bytes of the aggregated NAL unit after its 1-byte header (nal_size - 1 bytes)."
)]
pub struct StapBFormat {
    /// 16-bit decoding order number (DON) of the first aggregated NAL unit. Subsequent units increment DON modulo 65536.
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
        let nal_units =
            util::read_aggregated_trivial_nal_units(cursor, f.nal_size, f.nal_header, f.nal_unit)?;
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
        writer.write_u16_be(self.decode_order_number);
        for nalu in &self.nal_units {
            util::write_aggregated_stap_nal_unit(writer, nalu)?;
        }
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
