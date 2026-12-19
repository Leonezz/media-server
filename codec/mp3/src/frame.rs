use bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, WireCodecError, WireDecode, WireFrame, WireInspect,
    WireSchema,
};

use crate::{Mp3Config, Mp3Error, Mp3Header, SideInfo};

/// One physical Layer III frame. The coded data area includes the reservoir and
/// any ancillary bytes. Its boundaries generally differ from those of an ADU.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "mp3_frame")]
pub struct Mp3Frame {
    #[wire(skip)]
    pub header: Mp3Header,
    #[wire(hex)]
    pub crc: Option<u16>,
    pub side_info: SideInfo,
    pub main_data_and_ancillary: Bytes,
}

impl Mp3Frame {
    pub const fn config(&self) -> Mp3Config {
        self.header.config()
    }

    pub const fn frame_len(&self) -> usize {
        self.header.frame_len()
    }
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
        let side_info = c.msb_bits(
            f.side_info,
            c.remaining().min(header.side_info_len()),
            |b| SideInfo::decode(b, header.config(), data_len),
        )?;
        let main_data_and_ancillary = c.bytes(f.main_data_and_ancillary, data_len)?;
        Ok(Self {
            header,
            crc,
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
