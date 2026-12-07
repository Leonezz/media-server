use tokio_util::bytes::{Buf, Bytes};
use wire_codec::{ByteReader, ByteWriter, WireDecodeWith, WireEncode};

use super::errors::RtpH264Error;

// @see: RFC 6184 5.8. Fragmentation Units (FUs)
#[repr(u8)]
#[derive(Debug, Clone, Copy)]
pub enum FragmentationUnitPacketType {
    FUA = 28,
    FUB = 29,
}

impl From<FragmentationUnitPacketType> for u8 {
    fn from(value: FragmentationUnitPacketType) -> Self {
        value as u8
    }
}

impl TryFrom<u8> for FragmentationUnitPacketType {
    type Error = RtpH264Error;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            28 => Ok(Self::FUA),
            29 => Ok(Self::FUB),
            v => Err(RtpH264Error::InvalidH264PacketType(v)),
        }
    }
}

/// ```text
/// +---------------+
/// |0|1|2|3|4|5|6|7|
/// +-+-+-+-+-+-+-+-+
/// |S|E|R|   Type  |
/// +---------------+
/// ```
#[derive(Debug, Clone, Copy)]
pub struct FUHeader {
    pub start_bit: bool,
    pub end_bit: bool,
    pub reserved_bit: bool,
    pub nalu_type: u8,
}

impl FUHeader {
    pub const LEN: usize = 1;
}

impl From<FUHeader> for u8 {
    fn from(value: FUHeader) -> Self {
        ((value.start_bit as u8) << 7)
            | ((value.end_bit as u8) << 6)
            | ((value.reserved_bit as u8) << 5)
            | (value.nalu_type & 0b1_1111)
    }
}

impl From<u8> for FUHeader {
    fn from(value: u8) -> Self {
        Self {
            start_bit: (value & 0x80) != 0,
            end_bit: (value & 0x40) != 0,
            reserved_bit: ((value >> 5) & 0b1) == 0b1,
            nalu_type: value & 0b1_1111,
        }
    }
}

/// FU indicator
/// ```text
/// +---------------+
/// |0|1|2|3|4|5|6|7|
/// +-+-+-+-+-+-+-+-+
/// |F|NRI|   Type  |
/// +---------------+
/// ```
#[derive(Debug, Clone, Copy)]
pub struct FuIndicator {
    pub forbidden_zero_bit: bool,
    pub nal_ref_idc: u8,                      // 2 bits
    pub fu_type: FragmentationUnitPacketType, // 5 bits
}

impl FuIndicator {
    pub const LEN: usize = 1;
}

impl TryFrom<u8> for FuIndicator {
    type Error = RtpH264Error;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        let forbidden_zero_bit = ((value >> 7) & 0b1) == 0b1;
        assert!(!forbidden_zero_bit);
        let nal_ref_idc = (value >> 5) & 0b11;
        let fu_type = value & 0b1_1111;
        Ok(Self {
            forbidden_zero_bit,
            nal_ref_idc,
            fu_type: fu_type.try_into()?,
        })
    }
}

impl From<FuIndicator> for u8 {
    fn from(value: FuIndicator) -> Self {
        assert!(!value.forbidden_zero_bit);
        (value.nal_ref_idc << 5) | (u8::from(value.fu_type) & 0b1_1111)
    }
}

// FU-A
/// ```text
///  0                   1                   2                   3
///  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// | FU indicator  |   FU header   |                               |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+                               |
/// |                                                               |
/// |                          FU payload                           |
/// |                                                               |
/// |                               +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                               :...OPTIONAL RTP padding        |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// ```
#[derive(Debug, Clone)]
pub struct FUAPacket {
    pub indicator: FuIndicator,
    pub fu_header: FUHeader,
    pub payload: Bytes,
}

impl FUAPacket {
    #[inline]
    pub fn encoded_len(&self) -> usize {
        FuIndicator::LEN + FUHeader::LEN + self.payload.len()
    }
}

impl WireDecodeWith<FuIndicator> for FUAPacket {
    type Error = RtpH264Error;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        indicator: FuIndicator,
    ) -> Result<Self, Self::Error> {
        let fu_header: FUHeader = reader.read_u8()?.into();
        let payload = reader.read_remaining_bytes();
        Ok(Self {
            indicator,
            fu_header,
            payload,
        })
    }
}

impl WireEncode for FUAPacket {
    type Error = RtpH264Error;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u8(self.indicator.into());
        writer.write_u8(self.fu_header.into());
        writer.write_slice(&self.payload);
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

// FU-B
/// ```text
///  0                   1                   2                   3
///  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// | FU indicator  |   FU header   |              DON              |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                                                               |
/// |                         FU payload                            |
/// |                                                               |
/// |                               +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                               :...OPTIONAL RTP padding        |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// ```
#[derive(Debug)]
pub struct FUBPacket {
    pub indicator: FuIndicator,
    pub fu_header: FUHeader,
    pub decode_order_number: u16,
    pub payload: Bytes,
}

impl FUBPacket {
    #[inline]
    pub fn encoded_len(&self) -> usize {
        FuIndicator::LEN + FUHeader::LEN + 2 + self.payload.len()
    }
}

impl WireDecodeWith<FuIndicator> for FUBPacket {
    type Error = RtpH264Error;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        indicator: FuIndicator,
    ) -> Result<Self, Self::Error> {
        let fu_header: FUHeader = reader.read_u8()?.into();
        let decode_order_number = reader.read_u16_be()?;
        let payload = reader.read_remaining_bytes();
        Ok(Self {
            indicator,
            fu_header,
            decode_order_number,
            payload,
        })
    }
}

impl WireEncode for FUBPacket {
    type Error = RtpH264Error;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u8(self.indicator.into());
        writer.write_u8(self.fu_header.into());
        writer.write_u16_be(self.decode_order_number);
        writer.write_slice(&self.payload);
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

#[derive(Debug)]
pub enum FragmentedUnit {
    FuA(FUAPacket),
    FuB(FUBPacket),
}

impl FragmentedUnit {
    #[inline]
    pub fn encoded_len(&self) -> usize {
        match self {
            Self::FuA(packet) => packet.encoded_len(),
            Self::FuB(packet) => packet.encoded_len(),
        }
    }
}

impl WireDecodeWith<FuIndicator> for FragmentedUnit {
    type Error = RtpH264Error;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: FuIndicator,
    ) -> Result<Self, Self::Error> {
        match header.fu_type {
            FragmentationUnitPacketType::FUA => {
                Ok(Self::FuA(FUAPacket::decode_with(reader, header)?))
            }
            FragmentationUnitPacketType::FUB => {
                Ok(Self::FuB(FUBPacket::decode_with(reader, header)?))
            }
        }
    }
}

impl WireEncode for FragmentedUnit {
    type Error = RtpH264Error;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        match self {
            Self::FuA(packet) => packet.encode(writer),
            Self::FuB(packet) => packet.encode(writer),
        }
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
