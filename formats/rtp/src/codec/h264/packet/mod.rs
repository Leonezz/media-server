pub mod packetizer;
pub mod sequencer;

use std::sync::Arc;

use bytes::Buf;
use codec_common::{
    errors::{CodecCommonError, CodecCommonResult},
    video::{InbandAvcParameterSets, ParameterEvent, VideoConfig},
};
use codec_h264::nalu::NalUnit;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireDecodeWith, WireEncode,
    WireInspect, WireInspectWith, WireSchema,
};

use yams_diagnostics::ResultExt;

use crate::{header::RtpHeader, packet::RtpTrivialPacket};

use super::{RtpH264NalUnit, errors::RtpH264Error};

/// A complete, checked configuration shared by all access units that use it.
#[derive(Debug)]
struct AvcSnapshot {
    prefix: Vec<NalUnit>,
    config: (Vec<u8>, VideoConfig),
}

#[derive(Clone, Debug, Default)]
struct AvcParameters {
    sets: InbandAvcParameterSets,
    active: Option<Arc<AvcSnapshot>>,
}

impl AvcParameters {
    /// Install only fully checked updates. An SPS may precede its PPS, and
    /// parameter sets after a slice apply to the following picture.
    fn update(&mut self, units: &[NalUnit]) -> CodecCommonResult<()> {
        self.update_with(units, |_| {}).map(drop)
    }

    /// The callback receives a trial. Encoding and validating the resulting
    /// record may still fail. Only a successful return commits the trial.
    fn update_with(
        &mut self,
        units: &[NalUnit],
        emit: impl FnMut(ParameterEvent<'_>),
    ) -> CodecCommonResult<bool> {
        if !self.sets.needs_update(units) {
            return Ok(false);
        }
        let mut staged = self.sets.clone();
        let record = staged.observe_with(None, units, emit, Ok)?;
        let published = record.is_some();
        if let Some(record) = record {
            let mut prefix = Vec::with_capacity(
                record.sequence_parameter_sets.len() + record.picture_parameter_sets.len(),
            );
            for sps in &record.sequence_parameter_sets {
                prefix.push(
                    sps.parameter_set
                        .try_to_nalu()
                        .diagnose(CodecCommonError::EncodeH264ParameterSet)?,
                );
            }
            for pps in &record.picture_parameter_sets {
                prefix.push(
                    pps.parameter_set
                        .try_to_nalu()
                        .diagnose(CodecCommonError::EncodeH264ParameterSet)?,
                );
            }
            let signature = record
                .encode_to_vec()
                .diagnose(CodecCommonError::EncodeH264ParameterSet)?;
            let config = VideoConfig::from(record);
            config.validate_parameter_sets()?;
            self.active = Some(Arc::new(AvcSnapshot {
                prefix,
                config: (signature, config),
            }));
        }
        self.sets = staged;
        Ok(published)
    }
}

#[derive(Debug, WireSchema)]
#[wire(name = "rtp_h264_packet", spec = media_standards::RFC6184, syntax = "5")]
#[wire_transient(
    padding_bytes,
    domain = Reserved,
    doc = "Trailing RTP padding octets present when the header P bit is set. The final octet holds the total padding length."
)]
pub struct RtpH264Packet {
    /// Fixed RTP header with optional CSRC list and header extension.
    #[wire(domain = Structure)]
    pub header: RtpHeader,
    /// H.264 RTP payload (single, aggregated, or fragmented NAL unit) excluding any RTP padding trailer.
    #[wire(domain = Structure)]
    pub payload: RtpH264NalUnit,
}

impl RtpH264Packet {
    #[inline]
    pub fn encoded_len(&self) -> usize {
        let size = self.header.encoded_len() + self.payload.encoded_len();
        size + crate::util::padding::rtp_get_padding_size(size)
    }
}

impl WireInspect for RtpH264Packet {
    type Error = RtpH264Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let (header, padded) = cursor.scope(f.header, RtpHeader::decode_parts)?;
        if padded {
            let (len, padding) = crate::packet::payload_bounds(cursor, true)?;
            let payload = cursor.sub_bytes(f.payload, len, RtpH264NalUnit::decode_wire)?;
            cursor.advance(f.padding_bytes, usize::from(padding))?;
            return Ok(Self { header, payload });
        }
        Self::decode_wire_with(cursor, header)
    }
}

impl WireDecode for RtpH264Packet {
    type Error = RtpH264Error;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireInspectWith<RtpHeader> for RtpH264Packet {
    type Error = RtpH264Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        header: RtpHeader,
    ) -> Result<Self, Self::Error> {
        let payload = cursor.scope(Self::F.payload, RtpH264NalUnit::decode_wire)?;
        Ok(Self { header, payload })
    }
}

impl WireDecodeWith<RtpHeader> for RtpH264Packet {
    type Error = RtpH264Error;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: RtpHeader,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, header)
    }
}

impl TryFrom<RtpTrivialPacket> for RtpH264Packet {
    type Error = RtpH264Error;

    fn try_from(value: RtpTrivialPacket) -> Result<Self, Self::Error> {
        Self::decode_with_exact(value.payload, value.header)
    }
}

impl WireEncode for RtpH264Packet {
    type Error = RtpH264Error;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let payload = self.payload.encode_to_bytes()?;
        RtpTrivialPacket::new(self.header.clone(), payload).encode(writer)?;
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

impl TryInto<RtpTrivialPacket> for RtpH264Packet {
    type Error = RtpH264Error;

    fn try_into(self) -> Result<RtpTrivialPacket, Self::Error> {
        let payload = self.payload.encode_to_bytes()?;
        Ok(RtpTrivialPacket::new(self.header, payload))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    #[test]
    fn padded_h264_keeps_the_payload_inspection_tree_and_excludes_the_trailer() {
        let bytes = RtpTrivialPacket::new(
            RtpHeader::default(),
            Bytes::from_static(&[0x65, 0x11, 0x22]),
        )
        .encode_to_bytes()
        .unwrap();
        let report = RtpH264Packet::inspect_bytes(bytes.clone());
        assert!(report.tree.find_by_path("payload.first_byte").is_some());
        assert!(report.tree.find_by_path("padding_bytes").is_some());
        let decoded = RtpH264Packet::decode_exact(bytes.clone()).unwrap();
        assert_eq!(decoded.payload.encoded_len(), 3);
        assert_eq!(decoded.encode_to_bytes().unwrap(), bytes);
    }
}
