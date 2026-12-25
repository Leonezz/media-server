//! Packet reconstruction selects independent substream zero explicitly.
//! Other services remain visible with validated CRCs and exact wire ranges.
use bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, InspectOptions, InspectReport, StructSchema, WireDecodeWith,
    WireInspect, WireInspectWith,
};

use super::{BlockInfo, Channel, DecodedPcm, Decoder, Pending};
use crate::{Ac3Error, Eac3Frame, Eac3Packet};

/// The primary programme in a bounded packet. Additional channels carried
/// by dependent substreams and object-based rendering are not synthesized.
#[derive(Clone, Debug, PartialEq)]
pub struct DecodedEac3Primary {
    pub packet: Eac3Packet,
    pub channels: Vec<Channel>,
    pub samples: Vec<f32>,
    /// Offsets refer to the beginning of the whole packet.
    pub blocks: Vec<BlockInfo>,
}

impl DecodedEac3Primary {
    fn from_pcm(pcm: DecodedPcm<Eac3Packet>, blocks: Vec<BlockInfo>) -> Self {
        Self {
            packet: pcm.header,
            samples: pcm.samples,
            channels: pcm.channels,
            blocks,
        }
    }
}

impl Decoder {
    /// Reconstruct only the primary independent service. The whole packet
    /// must pass framing, topology and CRC checks to commit overlap history.
    pub fn decode_eac3_primary(&mut self, input: &[u8]) -> Result<DecodedEac3Primary, Ac3Error> {
        self.decode_record(input, DecodedEac3Primary::from_pcm)
    }

    /// Validate the whole packet and synthesize service zero without probes.
    pub fn decode_eac3_primary_pcm(
        &mut self,
        input: &[u8],
    ) -> Result<DecodedPcm<Eac3Packet>, Ac3Error> {
        self.pcm_record(input, None)
    }

    pub fn inspect_eac3_primary(
        &mut self,
        input: Bytes,
    ) -> InspectReport<DecodedEac3Primary, Ac3Error> {
        self.inspect_eac3_primary_with_options(input, InspectOptions::default())
    }

    pub fn inspect_eac3_primary_with_options(
        &mut self,
        input: Bytes,
        options: InspectOptions,
    ) -> InspectReport<DecodedEac3Primary, Ac3Error> {
        self.inspect_record(input, options, DecodedEac3Primary::from_pcm)
    }
}

impl WireDecodeWith<Pending<'_>> for DecodedPcm<Eac3Packet> {
    type Error = Ac3Error;
    fn decode_with<B: Buf + Clone>(
        c: &mut ByteReader<B>,
        ctx: Pending<'_>,
    ) -> Result<Self, Ac3Error> {
        Self::decode_wire_with(c, ctx)
    }
}

impl WireInspectWith<Pending<'_>> for DecodedPcm<Eac3Packet> {
    type Error = Ac3Error;
    const SCHEMA: &'static StructSchema = &Eac3Packet::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(c: &mut C, mut ctx: Pending<'_>) -> Result<Self, Ac3Error> {
        let mut channels = Vec::new();
        let mut samples = Vec::new();
        let mut offset = 0;
        let packet = Eac3Packet::read_with(c, |sub, primary| {
            let frame = if primary {
                let decoded = DecodedPcm::<Eac3Frame>::decode_wire_with(
                    sub,
                    Pending {
                        decoder: ctx.decoder,
                        blocks: ctx.blocks.as_deref_mut(),
                        offset,
                    },
                )?;
                if channels.is_empty() {
                    channels = decoded.channels;
                    samples = decoded.samples;
                } else {
                    samples.extend(decoded.samples);
                }
                decoded.header
            } else {
                let frame = Eac3Frame::decode_wire(sub)?;
                frame.validate_crc()?;
                frame
            };
            offset += frame.frame_size() * 8;
            Ok(frame)
        })?;
        Ok(Self {
            header: packet,
            channels,
            samples,
        })
    }
}
