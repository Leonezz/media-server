use crate::{
    codec::mpeg4_generic::{
        au_header::{AuHeaderLayout, AuHeaderSection, AuPosition},
        errors::{RtpMpeg4Error, RtpMpeg4Result},
        parameters::rfc3640::RtpMpeg4Fmtp,
    },
    errors::RtpError,
    header::{RtpHeader, RtpHeaderBuilder},
    packet::{
        RtpTrivialPacket,
        packetizer::{RtpTrivialPacketPacketizer, rtp_timestamp_from_pts_ns},
    },
    payload_types::rtp_payload_type::{audio_get_rtp_clockrate, get_audio_rtp_payload_type},
};
use codec_common::audio::AudioCodecCommon;
use tokio_util::bytes::{Bytes, BytesMut};
use utils::random;
use wire_codec::{ByteWriter, WireEncodeWith};
use yams_diagnostics::{ContextError, Diagnostic, frame};

#[derive(Debug)]
pub struct RtpMpeg4GenericPacketPacketizer {
    params: RtpMpeg4Fmtp,
    rtp_header: RtpHeader,
    rtp_clockrate: u64,
    first_frame_timestamp: Option<u64>,
    last_frame_timestamp: Option<u64>,
    rtp_timestamp_base: u64,
    access_units: Vec<Bytes>,
    mtu: usize,
}

impl RtpMpeg4GenericPacketPacketizer {
    pub fn new(mtu: usize, params: RtpMpeg4Fmtp, ssrc: u32) -> Self {
        let ts_base = random::random_u32();
        Self {
            params,
            rtp_header: RtpHeaderBuilder::new(
                get_audio_rtp_payload_type(AudioCodecCommon::AAC)
                    .unwrap()
                    .try_into()
                    .expect("static RTP payload type"),
            )
            .ssrc(ssrc)
            .timestamp(ts_base)
            .sequence_number(random::random_u16())
            .build(),
            access_units: vec![],
            rtp_clockrate: audio_get_rtp_clockrate(AudioCodecCommon::AAC).unwrap(),
            first_frame_timestamp: None,
            last_frame_timestamp: None,
            rtp_timestamp_base: u64::from(ts_base),
            mtu,
        }
    }
    pub fn params(&mut self, params: RtpMpeg4Fmtp) -> &mut Self {
        self.params = params;
        self
    }

    pub fn mtu(&mut self, mtu: usize) -> &mut Self {
        self.mtu = mtu;
        self
    }

    pub fn with_payload_type_and_clockrate(
        mut self,
        payload_type: crate::header::PayloadType,
        clock_rate: u64,
    ) -> Self {
        self.rtp_header.set_payload_type(payload_type);
        if clock_rate > 0 {
            self.rtp_clockrate = clock_rate;
        }
        self
    }

    fn build_packets(&self) -> RtpMpeg4Result<Vec<RtpTrivialPacket>> {
        if self.access_units.is_empty() {
            return Ok(Vec::new());
        }
        let Some(last) = self.last_frame_timestamp else {
            return Err(RtpError::MissingTimestamp { codec: "aac" }.into());
        };
        let first = self.first_frame_timestamp.unwrap_or(last);
        let layout = AuHeaderLayout::try_from(&self.params)?;
        let mut header = self.rtp_header.clone();
        header.timestamp =
            rtp_timestamp_from_pts_ns(last, first, self.rtp_timestamp_base, self.rtp_clockrate);
        let duration = if self.access_units.len() == 1 {
            0
        } else {
            self.params.au_duration()?
        };
        let mut result = Vec::new();
        for au in &self.access_units {
            if au.is_empty() {
                return Err(RtpMpeg4Error::AccessUnitEmpty);
            }
            let size = u64::try_from(au.len())
                .map_err(|_| RtpMpeg4Error::SyntaxError("AU too large".into()))?;
            // Each non-interleaved packet starts with AU index zero.
            let index = 0;
            let whole = layout.builder(AuPosition::First, size, index)?.build();
            let overhead = header.encoded_len() + 2 + usize::from(whole.bits_len()).div_ceil(8);
            // RtpTrivialPacket aligns the complete packet to four bytes.
            let capacity = (self.mtu / 4 * 4)
                .checked_sub(overhead)
                .filter(|n| *n != 0)
                .ok_or(RtpError::MTUTooSmall(self.mtu))?;
            let fragmented = au.len() > capacity;
            if fragmented && (!self.params.allow_fragmentation() || whole.au_size().is_none()) {
                return Err(RtpMpeg4Error::PacketizeToRtpFailed(
                    "AU cannot be fragmented with this layout".into(),
                ));
            }
            let mut fragments = au.chunks(capacity).peekable();
            let mut first_fragment = true;
            while let Some(bytes) = fragments.next() {
                // AU-size identifies the complete access unit. All its fragments
                // carry the same timestamp and absolute index, even the last.
                let au_header = if fragmented {
                    layout
                        .builder(
                            AuPosition::Fragment {
                                first: first_fragment,
                            },
                            size,
                            index,
                        )?
                        .rap_flag(true)
                        .build()
                } else {
                    whole.clone()
                };
                let section = AuHeaderSection::try_new(vec![au_header])?;
                let mut payload = BytesMut::with_capacity(section.encoded_len() + bytes.len());
                section.encode_with(&mut ByteWriter::new(&mut payload), &self.params)?;
                payload.extend_from_slice(bytes);
                header.marker = fragments.peek().is_none();
                result.push(RtpTrivialPacket::new(header.clone(), payload.freeze()));
                header.sequence_number = header.sequence_number.wrapping_add(1);
                first_fragment = false;
            }
            header.timestamp = header.timestamp.wrapping_add(duration);
        }
        Ok(result)
    }
}

impl RtpTrivialPacketPacketizer for RtpMpeg4GenericPacketPacketizer {
    fn build(&mut self) -> Result<Vec<RtpTrivialPacket>, RtpError> {
        let packets = self.build_packets().map_err(|error| match error {
            RtpMpeg4Error::RtpError(error) => error,
            other => {
                let frame = frame!(
                    "rtp.mpeg4_packetize",
                    mtu = self.mtu,
                    units = self.access_units.len()
                )
                .with_reason(other.diagnostic());
                ContextError::with_frame(other, frame)
                    .into_variant(RtpError::Mpeg4PacketizationFailed)
            }
        })?;
        if let Some(last) = packets.last() {
            self.first_frame_timestamp = self.first_frame_timestamp.or(self.last_frame_timestamp);
            self.rtp_header.sequence_number = last.header.sequence_number.wrapping_add(1);
        }
        self.access_units.clear();
        Ok(packets)
    }

    fn packetize(
        &mut self,
        item: crate::packet::packetizer::RtpPacketizerItem,
    ) -> Result<(), RtpError> {
        use crate::packet::packetizer::{RtpPacketizerAudioItem, RtpPacketizerItem};
        let RtpPacketizerItem::Audio(RtpPacketizerAudioItem::AAC(item)) = item else {
            return Err(RtpError::WrongPacketizer { expected: "aac" });
        };
        self.access_units.extend(item.access_units);
        Ok(())
    }

    fn set_rtp_header(&mut self, mut header: RtpHeader) {
        header.sequence_number = self.rtp_header.sequence_number;
        self.rtp_header = header;
    }

    fn set_frame_timestamp_ns(&mut self, timestamp: u64) {
        // A retry can call build() again. Starting a new timestamp explicitly
        // cancels the old, uncommitted batch rather than retiming its samples.
        if self.last_frame_timestamp != Some(timestamp) {
            self.discard_unbuilt();
        }
        self.last_frame_timestamp = Some(timestamp);
    }

    fn discard_unbuilt(&mut self) {
        self.access_units.clear();
    }

    fn get_rtp_clockrate(&self) -> u64 {
        self.rtp_clockrate
    }

    fn rtp_header(&self) -> &RtpHeader {
        &self.rtp_header
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::mpeg4_generic::packet::RtpMpeg4GenericPacket;
    use tokio_util::either::Either;
    use wire_codec::{WireDecode, WireEncode};

    #[test]
    fn fragments_repeat_full_size_and_index_until_the_marker() {
        let params = RtpMpeg4Fmtp {
            random_access_indication: Some(true),
            config: Bytes::from_static(&[0x11, 0x94]),
            ..Default::default()
        };
        let mut packetizer = RtpMpeg4GenericPacketPacketizer::new(25, params.clone(), 42);
        packetizer.set_frame_timestamp_ns(123);
        let data = Bytes::from_static(b"fragmented access unit");
        packetizer.access_units = vec![data.clone(), Bytes::from_static(b"next")];
        let mut packets = packetizer.build().unwrap();
        let next = packets.pop().unwrap();
        let first = &packets[0].header;
        assert!(packets.len() > 1);
        let mut body = Vec::new();
        for (i, packet) in packets.iter().enumerate() {
            let encoded = packet.encode_to_bytes().unwrap();
            assert!(encoded.len() <= 25);
            let decoded = RtpTrivialPacket::decode_exact(encoded).unwrap();
            assert_eq!(decoded.header.marker, i + 1 == packets.len());
            assert_eq!(decoded.header.timestamp, first.timestamp);
            assert_eq!(
                decoded.header.sequence_number,
                first.sequence_number.wrapping_add(i as u16)
            );
            let packet = RtpMpeg4GenericPacket::try_from((decoded, &params)).unwrap();
            let Either::Right(fragment) = packet.au_section.access_units_or_fragment else {
                panic!("missing fragment")
            };
            assert_eq!(fragment.header.au_size(), Some(data.len() as u64));
            assert_eq!(fragment.header.au_index(), Some(0));
            assert_eq!(fragment.header.rap_flag(), Some(i == 0));
            body.extend_from_slice(&fragment.body);
        }
        assert_eq!(body, data);
        assert_eq!(next.header.timestamp, first.timestamp.wrapping_add(960));
        assert!(next.header.marker);
        let decoded = RtpMpeg4GenericPacket::try_from((next, &params)).unwrap();
        assert_eq!(
            decoded.au_header_section.unwrap().headers()[0].au_index(),
            Some(0)
        );
    }

    #[test]
    fn aac_reassembly_checks_sequence_size_and_final_fragment() {
        use crate::{
            codec::mpeg4_generic::packet::sequencer::RtpMpeg4GenericSequencer,
            packet::sequencer::RtpBufferedSequencer,
        };
        let params = RtpMpeg4Fmtp::default();
        let mut packetizer = RtpMpeg4GenericPacketPacketizer::new(24, params.clone(), 42);
        packetizer.set_frame_timestamp_ns(0);
        packetizer.access_units.push(Bytes::from(vec![0x33; 22]));
        let packets = packetizer.build().unwrap();
        assert_eq!(packets.len(), 3);
        let mut sequence = RtpMpeg4GenericSequencer::try_new(params.clone(), 22).unwrap();
        sequence.enqueue(packets[0].clone()).unwrap();
        let error = sequence.enqueue(packets[2].clone()).unwrap_err();
        assert!(matches!(
            yams_diagnostics::find_source::<RtpMpeg4Error>(&error),
            Some(RtpMpeg4Error::InvalidFragment)
        ));
        let report = yams_diagnostics::DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "rtp.mpeg4_fragment");
        assert_eq!(report.frames()[0].operation(), "rtp.mpeg4_sequence");
        assert!(sequence.try_dump().is_empty());
        let mut small = RtpMpeg4GenericSequencer::try_new(params, 21).unwrap();
        assert!(small.enqueue(packets[0].clone()).is_err());
        for pkt in packets {
            sequence.enqueue(pkt).unwrap();
        }
        assert_eq!(sequence.try_dump().len(), 1);
        packetizer.set_frame_timestamp_ns(21_333_333);
        packetizer.access_units.push(Bytes::from(vec![0x44; 22]));
        for pkt in packetizer.build().unwrap() {
            sequence.enqueue(pkt).unwrap();
        }
        assert_eq!(sequence.try_dump().len(), 1);
    }

    #[test]
    fn multiple_aus_need_a_clock_but_a_single_au_does_not() {
        let mut packetizer = RtpMpeg4GenericPacketPacketizer::new(1200, Default::default(), 42);
        packetizer.set_frame_timestamp_ns(0);
        let seq = packetizer.rtp_header.sequence_number;
        packetizer.access_units = vec![Bytes::from_static(b"a"), Bytes::from_static(b"b")];
        assert!(packetizer.build().is_err());
        assert_eq!(packetizer.rtp_header.sequence_number, seq);
        packetizer.set_frame_timestamp_ns(0);
        packetizer.access_units = vec![Bytes::from_static(b"a")];
        assert_eq!(packetizer.build().unwrap().len(), 1);
    }

    #[test]
    fn abandoned_aac_batch_does_not_start_the_clock() {
        let mut p = RtpMpeg4GenericPacketPacketizer::new(16, Default::default(), 42);
        p.set_frame_timestamp_ns(0);
        p.access_units.push(Bytes::from_static(b"old"));
        assert!(p.build().is_err());
        p.set_frame_timestamp_ns(1_000_000_000);
        p.mtu(1200);
        p.access_units.push(Bytes::from_static(b"new"));
        let output = p.build().unwrap();
        assert_eq!(output.len(), 1);
        assert!(output[0].payload.ends_with(b"new"));
        assert_eq!(output[0].header.timestamp, p.rtp_timestamp_base as u32);
    }

    #[test]
    fn tiny_mtu_rejects_before_consuming_a_frame_or_sequence_number() {
        let mut packetizer = RtpMpeg4GenericPacketPacketizer::new(16, Default::default(), 42);
        packetizer.set_frame_timestamp_ns(0);
        packetizer.access_units.push(Bytes::from_static(b"abc"));
        let seq = packetizer.rtp_header.sequence_number;
        assert!(matches!(packetizer.build(), Err(RtpError::MTUTooSmall(16))));
        packetizer.mtu(20);
        let packets = packetizer.build().unwrap();
        assert_eq!(packets[0].header.sequence_number, seq);
    }
}
