#[cfg(feature = "framed")]
pub mod framed;
pub mod packetizer;
pub mod sequencer;

use bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireSchema,
};

use crate::{errors::RtpError, header::RtpHeader, util::padding::rtp_get_padding_size};

#[derive(Debug, Clone, WireSchema)]
#[wire(name = "rtp_trivial_packet", spec = media_standards::RFC3550, syntax = "5.1")]
#[wire_transient(
    padding_bytes,
    domain = Reserved,
    doc = "Trailing RTP padding octets present when the header P bit is set. The final octet holds the total padding length."
)]
pub struct RtpTrivialPacket {
    /// Fixed RTP header with optional CSRC list and header extension.
    #[wire(domain = Structure)]
    pub header: RtpHeader,
    /// Unparsed RTP payload bytes bounded by the packet end and any P-bit padding trailer.
    #[wire(domain = Opaque)]
    pub payload: Bytes,
    /// Exact length for decoded packets and padding probes. Packetizers align
    /// new media packets to a 32-bit boundary, even after replacing a payload.
    #[wire(skip)]
    padding: Option<u8>,
}

impl RtpTrivialPacket {
    pub fn new(header: RtpHeader, payload: Bytes) -> Self {
        Self {
            header,
            payload,
            padding: None,
        }
    }

    pub fn with_padding(mut self, bytes: u8) -> Self {
        self.padding = Some(bytes);
        self
    }

    pub fn padding_len(&self) -> u8 {
        self.padding.unwrap_or_else(|| {
            // The fixed header, CSRCs and extension are all word aligned.
            u8::try_from(rtp_get_padding_size(self.payload.len())).expect("at most three pad bytes")
        })
    }

    /// An RTP padding probe occupies a sequence number but carries no media.
    pub fn is_padding_only(&self) -> bool {
        self.payload.is_empty() && self.padding_len() != 0
    }

    pub fn encoded_len(&self) -> usize {
        self.header.encoded_len() + self.payload.len() + usize::from(self.padding_len())
    }
}

/// Read the P-bit trailer before handing the bounded media bytes to a codec.
/// A padding probe may consist entirely of padding.
pub(crate) fn payload_bounds<C: ByteCursor>(
    cursor: &C,
    padded: bool,
) -> Result<(usize, u8), RtpError> {
    let len = cursor.remaining();
    if len == 0 {
        return Err(RtpError::EmptyPayload);
    }
    let mut padding = [0];
    if padded {
        cursor.peek_tail(&mut padding);
        if padding[0] == 0 || usize::from(padding[0]) > len {
            return Err(RtpError::BadPaddingSize(usize::from(padding[0])));
        }
    }
    Ok((len - usize::from(padding[0]), padding[0]))
}

impl WireInspect for RtpTrivialPacket {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let (header, padded) = cursor.scope(f.header, RtpHeader::decode_parts)?;
        let (len, padding) = payload_bounds(cursor, padded)?;
        let payload = cursor.bytes(f.payload, len)?;
        if padded {
            cursor.advance(f.padding_bytes, usize::from(padding))?;
        }
        Ok(Self::new(header, payload).with_padding(padding))
    }
}

impl WireDecode for RtpTrivialPacket {
    type Error = RtpError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for RtpTrivialPacket {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let padding = self.padding_len();
        if self.payload.is_empty() && padding == 0 {
            return Err(RtpError::EmptyPayload);
        }
        self.header.encode_parts(writer, padding != 0)?;
        writer.write_slice(&self.payload);
        if padding != 0 {
            writer.write_zeros(usize::from(padding - 1));
            writer.write_u8(padding);
        }
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header::{PayloadType, RtpHeaderBuilder, RtpHeaderExtension};
    use bytes::BytesMut;

    #[test]
    fn header_bounds_are_enforced_before_encoding() {
        assert!(matches!(
            PayloadType::try_from(128),
            Err(RtpError::InvalidPayloadType(128))
        ));
        let mut builder = RtpHeaderBuilder::new(PayloadType::try_from(127).unwrap());
        for index in 1..=15 {
            builder = builder.csrc(index).unwrap();
        }
        let header = builder.build();
        assert_eq!(header.csrcs(), &(1..=15).collect::<Vec<_>>());
        let mut builder = RtpHeaderBuilder::new(Default::default());
        for index in 1..=15 {
            builder = builder.csrc(index).unwrap();
        }
        assert!(matches!(builder.csrc(16), Err(RtpError::TooManyCSRC)));

        let mut packet = RtpTrivialPacket::new(header, Bytes::from_static(b"abc"));
        let ext = RtpHeaderExtension::try_new(0x1234, Bytes::from_static(b"12345678")).unwrap();
        packet.header.set_extension(ext);
        let wire = packet.encode_to_bytes().unwrap();
        assert_eq!(wire[0], 0xbf);
        assert_eq!(wire[1], 127);
        assert_eq!(&wire[74..76], &[0, 2]);
        assert_eq!(wire.last(), Some(&1));
        let mut parsed = RtpTrivialPacket::decode_exact(wire.clone()).unwrap();
        assert_eq!(parsed.header.csrcs(), packet.header.csrcs());
        assert_eq!(parsed.payload, packet.payload);
        assert_eq!(parsed.encode_to_bytes().unwrap(), wire);
        parsed.header.clear_extension();
        assert_eq!(parsed.encode_to_bytes().unwrap()[0], 0xaf);
    }

    #[test]
    fn padding_version_and_extension_lengths_are_checked() {
        assert!(RtpHeaderExtension::try_new(0, Bytes::from_static(b"bad")).is_err());
        let length = usize::from(u16::MAX) * 4;
        let max = RtpHeaderExtension::try_new(0, Bytes::from(vec![0; length])).unwrap();
        assert_eq!(max.length_words(), u16::MAX);
        assert!(RtpHeaderExtension::try_new(0, Bytes::from(vec![0; length + 4])).is_err());

        let packet = RtpTrivialPacket::new(RtpHeader::default(), Bytes::new());
        assert!(!packet.is_padding_only());
        let mut output = BytesMut::from(&b"prefix"[..]);
        assert!(packet.encode(&mut ByteWriter::new(&mut output)).is_err());
        assert_eq!(&output[..], b"prefix");
        let mut wire = packet.with_padding(16).encode_to_vec().unwrap();
        let probe = RtpTrivialPacket::decode_exact(&wire[..]).unwrap();
        assert_eq!(probe.padding_len(), 16);
        assert!(probe.is_padding_only());
        assert!(probe.payload.is_empty());
        assert_eq!(probe.encode_to_vec().unwrap(), wire);
        for n in [0, 17] {
            *wire.last_mut().unwrap() = n;
            assert!(matches!(
                RtpTrivialPacket::decode_exact(&wire[..]),
                Err(RtpError::BadPaddingSize(_))
            ));
        }
        wire[0] = 0x40;
        assert!(matches!(
            RtpTrivialPacket::decode_exact(&wire[..]),
            Err(RtpError::InvalidVersion(1))
        ));
        let report = RtpTrivialPacket::inspect_slice(&wire);
        assert!(report.tree.find_by_path("header.flags.version").is_some());
    }
}
