use bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, SyntaxValue, WireCodecError, WireDecode, WireFrame,
    WireInspect, WireSchema,
};

use crate::{Mp3Config, Mp3Error, Mp3Header, SideInfo};

/// One physical Layer III frame. The coded data area includes the reservoir and
/// any ancillary bytes. Its boundaries generally differ from those of an ADU.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "mp3_frame")]
#[wire_computed(crc_valid)]
#[wire_scope(main_data)]
pub struct Mp3Frame {
    #[wire(skip)]
    pub header: Mp3Header,
    #[wire(hex)]
    pub crc: Option<u16>,
    #[wire(skip)]
    calculated_crc: Option<u16>,
    pub side_info: SideInfo,
    pub main_data_and_ancillary: Bytes,
}

impl Mp3Frame {
    /// ISO/IEC 11172-3 Table B.5 and 13818-3 §2.4.2.4 protect bits
    /// 16..32 of the header and the side information. Main data and
    /// ancillary bytes are outside the CRC. Keep damaged frames inspectable.
    pub fn validate_crc(&self) -> Result<(), Mp3Error> {
        if let (Some(expected), Some(actual)) = (self.calculated_crc, self.crc)
            && expected != actual
        {
            return Err(Mp3Error::Crc { expected, actual });
        }
        Ok(())
    }

    pub const fn config(&self) -> Mp3Config {
        self.header.config()
    }

    pub const fn frame_len(&self) -> usize {
        self.header.frame_len()
    }
}

fn crc16(header: &[u8], side: &[u8]) -> u16 {
    // MSB first, x^16 + x^15 + x^2 + 1, all-ones initial register.
    let mut crc = 0xffffu16;
    for &byte in header.iter().chain(side) {
        crc ^= u16::from(byte) << 8;
        for _ in 0..8 {
            crc = (crc << 1) ^ if crc & 0x8000 != 0 { 0x8005 } else { 0 };
        }
    }
    crc
}

impl WireFrame for Mp3Frame {
    fn peek_frame_len(input: &[u8]) -> Result<Option<usize>, Mp3Error> {
        match Mp3Header::decode(&mut ByteReader::from_slice(input)) {
            Ok(header) => Ok(Some(header.frame_len())),
            Err(Mp3Error::Wire(WireCodecError::UnexpectedEof { .. })) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

impl WireInspect for Mp3Frame {
    type Error = Mp3Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Mp3Error> {
        let f = &Self::F;
        let mut header_bytes = [0; Mp3Header::LEN];
        c.peek_up_to(&mut header_bytes);
        let header = Mp3Header::decode_wire(c)?;
        let crc = if header.protection_absent {
            None
        } else {
            Some(c.u16_be(f.crc)?)
        };
        // At the lowest valid bitrate and highest sample rate a frame still
        // holds 24 bytes (LSF) or 96 bytes (MPEG-1), including CRC and side info.
        let data_len = header.frame_len()
            - Mp3Header::LEN
            - 2 * usize::from(crc.is_some())
            - header.side_info_len();
        let calculated_crc = crc.map(|_| {
            let mut side = [0; 32];
            let len = c.peek_up_to(&mut side[..header.side_info_len()]);
            crc16(&header_bytes[2..], &side[..len])
        });
        let side_info = c.msb_bits(
            f.side_info,
            c.remaining().min(header.side_info_len()),
            |b| SideInfo::decode(b, header.config(), data_len),
        )?;
        if let Some(expected) = calculated_crc {
            c.computed(f.crc_valid, || {
                (SyntaxValue::Bool(Some(expected) == crc), None)
            });
        }
        let main_data_and_ancillary = c.scope(f.main_data, |c| {
            c.bytes(f.main_data_and_ancillary, data_len)
        })?;
        Ok(Self {
            header,
            crc,
            calculated_crc,
            side_info,
            main_data_and_ancillary,
        })
    }
}

impl WireDecode for Mp3Frame {
    type Error = Mp3Error;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Mp3Error> {
        Self::decode_wire(reader)
    }
}
