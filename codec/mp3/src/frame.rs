use bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, SyntaxValue, WireCodecError, WireDecode, WireFrame,
    WireInspect, WireSchema,
};

use crate::{Mp3Config, Mp3Error, Mp3Header, SideInfo};

/// Single physical MPEG Audio Layer III frame containing header, optional CRC-16, side information, and physical main-data/ancillary payload.
///
/// The coded data area includes the bit reservoir and any ancillary bytes; its boundaries generally differ from those of an ADU.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "mp3_frame",
    spec = media_standards::ISO_11172_3_1993,
    syntax = "2.4.1.2",
    semantics = "2.4.2.7",
    reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.2.7", role = semantics)
)]
#[wire_computed(
    crc_valid,
    doc = "Whether the transmitted 16-bit crc matches the CRC-16 (polynomial x^16 + x^15 + x^2 + 1, initial 0xffff) computed over header bytes 2..4 and side_info; emitted only when crc is present.",
    semantics = "2.4.2.4",
    reference(spec = media_standards::ISO_11172_3_1993, clause = "Table B.5", role = constraint),
    reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.2.4", role = semantics)
)]
#[wire_scope(
    main_data,
    local,
    doc = "Physical payload envelope holding main-data reservoir bytes and any trailing ancillary bytes in this frame."
)]
pub struct Mp3Frame {
    #[wire(skip)]
    pub header: Mp3Header,
    /// Optional 16-bit CRC present when header.protection_absent is false, protecting header bits 16..32 and side_info.
    #[wire(
        hex,
        syntax = "2.4.1.4",
        semantics = "2.4.2.4",
        reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.2.4", role = semantics)
    )]
    pub crc: Option<u16>,
    #[wire(skip)]
    calculated_crc: Option<u16>,
    /// Fixed-length Layer III side information (17/32 bytes for MPEG-1 mono/stereo; 9/17 bytes for MPEG-2 LSF and MPEG-2.5 mono/stereo).
    #[wire(
        syntax = "2.4.1.7",
        semantics = "2.4.2.7",
        reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.1.7", role = syntax),
        reference(spec = media_standards::ISO_13818_3_1998, clause = "2.4.2.7", role = semantics)
    )]
    pub side_info: SideInfo,
    /// Physical frame payload bytes following side_info (frame_length - 4 - crc_bytes - side_info_len), carrying bit-reservoir bytes and optional ancillary data.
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

    /// Physical, frame-relative granule/channel side information, including
    /// part2_3_length even when the main data is empty. Both window branches
    /// have the same width (ISO/IEC 11172-3 and 13818-3 §2.4.1.7).
    pub fn channel_side_bits(
        &self,
        granule: usize,
        channel: usize,
    ) -> Option<std::ops::Range<usize>> {
        const MPEG1_BITS: usize = 59;
        const LSF_BITS: usize = 63;
        let (count, width) = match self.config().version() {
            crate::MpegVersion::Mpeg1 => (2, MPEG1_BITS),
            crate::MpegVersion::Mpeg2 | crate::MpegVersion::Mpeg25 => (1, LSF_BITS),
        };
        let channels = usize::from(self.config().channels());
        if granule >= count || channel >= channels {
            return None;
        }
        let end = self.header.main_data_offset() * 8;
        let start = end - ((count - granule) * channels - channel) * width;
        Some(start..start + width)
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
        let data_len = header.frame_len() - header.main_data_offset();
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
