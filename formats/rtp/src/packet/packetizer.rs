use bytes::Bytes;

/// Pure codec-level RTP payloadizer contract (for H.264 / HEVC / VP8 / VP9 / AV1 / Opus / AAC).
///
/// Splits a single media frame into `(marker_bit, rtp_payload_bytes)` chunks bounded by
/// `max_payload_len`, decoupled from RTP sequence numbers, SSRC, or RTP header extensions.
pub trait RtpPayloadizer {
    type Frame;
    type Error;

    fn payloadize(
        &mut self,
        frame: Self::Frame,
        max_payload_len: usize,
        out: &mut Vec<(bool, Bytes)>,
    ) -> Result<(), Self::Error>;
}

/// Convert relative to a fixed origin. Video may be sent out of presentation
/// order. Round half ticks away from zero, then wrap in the RTP clock domain.
pub fn rtp_timestamp_from_pts_ns(pts_ns: u64, origin_ns: u64, initial: u64, rate: u64) -> u32 {
    let delta = i128::from(pts_ns) - i128::from(origin_ns);
    let magnitude = (delta.unsigned_abs() * u128::from(rate) + 500_000_000) / 1_000_000_000;
    if delta < 0 {
        (initial as u32).wrapping_sub(magnitude as u32)
    } else {
        (initial as u32).wrapping_add(magnitude as u32)
    }
}

#[test]
fn rtp_clock_preserves_submillisecond_ticks_reordering_and_wrap() {
    for (ns, ticks) in [(2_500_000, 120), (5_000_000, 240), (21_333_333, 1024)] {
        assert_eq!(rtp_timestamp_from_pts_ns(ns, 0, 0, 48_000), ticks);
    }
    assert_eq!(rtp_timestamp_from_pts_ns(1, 0, 0, 500_000_000), 1);
    assert_eq!(rtp_timestamp_from_pts_ns(0, 1, 0, 500_000_000), u32::MAX);
    assert_eq!(
        rtp_timestamp_from_pts_ns(10_000_000, 20_000_000, 1000, 90_000),
        100
    );
    assert_eq!(
        rtp_timestamp_from_pts_ns(1_000_000, 0, u32::MAX as u64, 90_000),
        89
    );
    for i in [1u64, 1_000, 100_000, 10_000_000] {
        let samples = i * 1024;
        assert_eq!(
            rtp_timestamp_from_pts_ns(samples * 1_000_000_000 / 44_100, 0, 0, 44_100),
            samples as u32
        );
    }
}

#[cfg(feature = "codecs")]
pub use media::*;

#[cfg(feature = "codecs")]
mod media {
    use crate::{
        errors::RtpError,
        header::{PayloadType, RtpHeader, RtpHeaderBuilder},
        packet::RtpTrivialPacket,
    };
    use bytes::{Bytes, BytesMut};
    use codec_h264::nalu::NalUnit;
    use codec_hevc::nalu::HevcNalUnit;
    use utils::random::{random_u16, random_u32};
    use wire_codec::{ByteWriter, WireEncode};

    /// A batch may fail after earlier frames have been prepared. Keep their
    /// packets private until the sequence number and clock can advance together.
    #[derive(Debug, Clone, Default)]
    pub(crate) struct FramePackets {
        pub(crate) timestamp_ns: u64,
        pub(crate) origin_ns: Option<u64>,
        pending: Vec<RtpTrivialPacket>,
    }

    impl FramePackets {
        pub(crate) fn timestamp(&self, header: &RtpHeader, rate: u64) -> u32 {
            super::rtp_timestamp_from_pts_ns(
                self.timestamp_ns,
                self.origin_ns.unwrap_or(self.timestamp_ns),
                u64::from(header.timestamp),
                rate,
            )
        }

        pub(crate) fn commit(&mut self, header: &mut RtpHeader, packets: Vec<RtpTrivialPacket>) {
            let Some(last) = packets.last() else { return };
            self.origin_ns.get_or_insert(self.timestamp_ns);
            header.sequence_number = last.header.sequence_number.wrapping_add(1);
            if self.pending.is_empty() {
                self.pending = packets;
            } else {
                self.pending.extend(packets);
            }
        }

        pub(crate) fn build(&mut self) -> Vec<RtpTrivialPacket> {
            std::mem::take(&mut self.pending)
        }

        pub(crate) fn is_empty(&self) -> bool {
            self.pending.is_empty()
        }
    }

    /// VP8 and VP9 both use a 90 kHz clock and a wrapping 15-bit PictureID.
    #[derive(Debug, Clone)]
    pub(crate) struct VpPacketizer {
        pub(crate) header: RtpHeader,
        pub(crate) packets: FramePackets,
        mtu: usize,
        next_picture_id: u16,
    }

    impl VpPacketizer {
        pub(crate) const CLOCK_RATE: u64 = 90_000;

        pub(crate) fn new(mtu: usize, ssrc: u32, payload_type: PayloadType) -> Self {
            Self {
                header: RtpHeaderBuilder::new(payload_type)
                    .sequence_number(random_u16())
                    .timestamp(random_u32())
                    .ssrc(ssrc)
                    .build(),
                mtu,
                next_picture_id: random_u16() & 0x7fff,
                packets: FramePackets::default(),
            }
        }

        pub(crate) fn packetize<D, F>(
            &mut self,
            frames: Vec<Bytes>,
            prepare: impl Fn(usize, &Bytes, u16) -> Result<F, RtpError>,
        ) -> Result<(), RtpError>
        where
            D: WireEncode<Error = RtpError>,
            F: Fn(bool, bool) -> D,
        {
            // Both descriptors below include PictureID and take at most four bytes.
            let capacity = (self.mtu & !3).saturating_sub(self.header.encoded_len() + 4);
            if capacity == 0 {
                return Err(RtpError::MTUTooSmall(self.mtu));
            }
            let timestamp = self.packets.timestamp(&self.header, Self::CLOCK_RATE);
            let mut sequence = self.header.sequence_number;
            let mut picture_id = self.next_picture_id;
            let mut packets = Vec::with_capacity(frames.len());
            for (frame_index, frame) in frames.into_iter().enumerate() {
                let descriptor = prepare(frame_index, &frame, picture_id)?;
                picture_id = (picture_id + 1) & 0x7fff;
                let chunks = frame.chunks(capacity);
                let count = chunks.len();
                for (i, chunk) in chunks.enumerate() {
                    let last = i + 1 == count;
                    let desc = descriptor(i == 0, last);
                    let mut payload =
                        BytesMut::with_capacity(desc.encoded_size_hint() + chunk.len());
                    let mut writer = ByteWriter::new(&mut payload);
                    desc.encode(&mut writer)?;
                    writer.write_slice(chunk);
                    let mut header = self.header.clone();
                    header.timestamp = timestamp;
                    header.sequence_number = sequence;
                    header.marker = last;
                    packets.push(RtpTrivialPacket::new(header, payload.freeze()));
                    sequence = sequence.wrapping_add(1);
                }
            }
            self.packets.commit(&mut self.header, packets);
            self.next_picture_id = picture_id;
            Ok(())
        }
    }

    #[derive(Debug)]
    pub struct RtpTrivialPacketizerH264Item {
        pub nalus: Vec<NalUnit>,
    }

    #[derive(Debug)]
    pub struct RtpTrivialPacketizerHevcItem {
        pub nalus: Vec<HevcNalUnit>,
    }

    /// A configuration change is staged without consuming a media timestamp or sequence.
    #[derive(Debug)]
    pub enum RtpTrivialPacketizerVvcItem {
        Config(Box<codec_vvc::VvcConfig>),
        AccessUnit(Box<codec_vvc::VvcAccessUnit<()>>),
    }

    #[derive(Debug)]
    pub struct RtpTrivialPacketizerVp8Item {
        pub frames: Vec<Bytes>,
    }

    #[derive(Debug)]
    pub struct RtpTrivialPacketizerVp9Item {
        pub frames: Vec<Bytes>,
    }

    #[derive(Debug)]
    pub struct RtpTrivialPacketizerAv1Item {
        pub frames: Vec<Bytes>,
    }

    #[derive(Debug)]
    pub struct RtpTrivialPacketizerAACItem {
        pub access_units: Vec<Bytes>,
    }

    #[derive(Debug)]
    pub struct RtpTrivialPacketizerOpusItem {
        pub frames: Vec<Bytes>,
    }

    #[derive(Debug)]
    pub enum RtpPacketizerVideoItem {
        H264(RtpTrivialPacketizerH264Item),
        Hevc(RtpTrivialPacketizerHevcItem),
        Vvc(RtpTrivialPacketizerVvcItem),
        Av1(RtpTrivialPacketizerAv1Item),
        Vp8(RtpTrivialPacketizerVp8Item),
        Vp9(RtpTrivialPacketizerVp9Item),
    }

    #[derive(Debug)]
    pub enum RtpPacketizerAudioItem {
        AAC(RtpTrivialPacketizerAACItem),
        Opus(RtpTrivialPacketizerOpusItem),
        /// One complete frame, or consecutive complete frames for one aggregate.
        Mpa(Vec<Bytes>),
        Ac3(Vec<Bytes>),
        Pcmu(Vec<Bytes>),
        Pcma(Vec<Bytes>),
        G722(Vec<Bytes>),
    }

    #[derive(Debug)]
    pub enum RtpPacketizerItem {
        Video(RtpPacketizerVideoItem),
        Audio(RtpPacketizerAudioItem),
    }

    /// Object-safe runtime RTP packetizer contract for dynamic per-track dispatch in RTSP/WebRTC.
    pub trait RtpTrivialPacketPacketizer {
        fn set_rtp_header(&mut self, header: RtpHeader);
        fn set_frame_timestamp_ns(&mut self, timestamp: u64);
        fn get_rtp_clockrate(&self) -> u64;
        fn rtp_header(&self) -> &RtpHeader;
        fn packetize(&mut self, item: RtpPacketizerItem) -> Result<(), RtpError>;
        fn build(&mut self) -> Result<Vec<RtpTrivialPacket>, RtpError>;
        /// Abandon the current unbuilt sample after a failed build. Codecs that
        /// assemble packets atomically in packetize() have no such sample.
        fn discard_unbuilt(&mut self) {}
        /// A built sample was abandoned before its last packet was handed off.
        /// Invalidate assumptions about the receiver's cached in-band state.
        /// `handed_off` is the cumulative packet count across batches.
        /// Zero means the entire sample can still be rolled back.
        fn discard_built(&mut self, _handed_off: usize) {}
    }
}

#[cfg(all(test, feature = "codecs"))]
mod tests {
    use super::*;
    use crate::{
        codec::{
            av1::RtpAv1Packetizer, hevc::RtpHevcPacketizer, opus::RtpOpusPacketizer,
            vp8::RtpVp8Packetizer, vp9::RtpVp9Packetizer,
        },
        errors::RtpError,
    };
    use yams_diagnostics::{Diagnostic, DiagnosticReport};

    #[test]
    fn bad_payload_fields_record_the_actual_validation_site() {
        for (field, error) in [
            (
                "vp8.partition_id",
                crate::codec::vp8::Vp8PartitionIndex::try_new(8).unwrap_err(),
            ),
            (
                "vp9.p_diff",
                crate::codec::vp9::Vp9PDiff::try_new(0).unwrap_err(),
            ),
        ] {
            assert!(matches!(error, RtpError::PayloadField { field: name, .. } if name == field));
            let reason = error.diagnostic().unwrap();
            assert_eq!(reason.code(), "rtp.payload_field");
            assert!(reason.origin().unwrap().file().ends_with("descriptor.rs"));
        }
    }

    fn frame_packet(codec: &str, frames: Vec<Bytes>) -> RtpPacketizerItem {
        match codec {
            "vp8" => {
                RtpPacketizerItem::Video(RtpPacketizerVideoItem::Vp8(RtpTrivialPacketizerVp8Item {
                    frames,
                }))
            }
            "vp9" => {
                RtpPacketizerItem::Video(RtpPacketizerVideoItem::Vp9(RtpTrivialPacketizerVp9Item {
                    frames,
                }))
            }
            "av1" => {
                RtpPacketizerItem::Video(RtpPacketizerVideoItem::Av1(RtpTrivialPacketizerAv1Item {
                    frames,
                }))
            }
            "opus" => RtpPacketizerItem::Audio(RtpPacketizerAudioItem::Opus(
                RtpTrivialPacketizerOpusItem { frames },
            )),
            _ => unreachable!(),
        }
    }

    #[test]
    fn invalid_second_frame_does_not_commit_a_prefix_or_start_the_sender_clock() {
        for codec in ["vp8", "vp9", "av1", "opus"] {
            let mut p: Box<dyn RtpTrivialPacketPacketizer> = match codec {
                "vp8" => Box::new(RtpVp8Packetizer::with_mtu_and_ssrc(1200, 42)),
                "vp9" => Box::new(RtpVp9Packetizer::with_mtu_and_ssrc(1200, 42)),
                "av1" => Box::new(RtpAv1Packetizer::with_mtu_and_ssrc(1200, 42)),
                "opus" => Box::new(RtpOpusPacketizer::with_ssrc(42)),
                _ => unreachable!(),
            };
            let (good, bad): (&'static [u8], &'static [u8]) = match codec {
                "vp8" => (&[0x31, 0, 0, 0x55], &[0x51, 0, 0, 0x55]),
                "vp9" => (&[0x88], &[0x8b, 0, 0xc1, 1, 1, 0xc1]),
                "av1" => (&[0x32, 1, 0], &[0x0a, 1, 0xe0]),
                "opus" => (&[0xfc, 1], &[0x03]),
                _ => unreachable!(),
            };
            let initial = p.rtp_header().clone();
            let good = Bytes::from_static(good);
            p.set_frame_timestamp_ns(0);
            let error = p
                .packetize(frame_packet(
                    codec,
                    vec![good.clone(), Bytes::from_static(bad)],
                ))
                .unwrap_err();
            let report = DiagnosticReport::capture(&error);
            assert!(
                report.to_string().contains("frame_index=1"),
                "{codec} {report}"
            );
            assert_eq!(p.rtp_header().sequence_number, initial.sequence_number);
            assert!(p.build().unwrap().is_empty(), "{codec}");
            p.set_frame_timestamp_ns(1_000_000_000);
            p.packetize(frame_packet(codec, vec![good.clone()]))
                .unwrap();
            // A later failure must also leave an already accepted batch intact.
            p.packetize(frame_packet(codec, vec![good, Bytes::from_static(bad)]))
                .unwrap_err();
            let recovered = p.build().unwrap();
            assert_eq!(recovered.len(), 1, "{codec}");
            assert_eq!(recovered[0].header.timestamp, initial.timestamp, "{codec}");
            assert_eq!(recovered[0].header.sequence_number, initial.sequence_number);
        }
    }

    #[test]
    fn packetizer_mismatch_never_retains_media_in_an_error() {
        let cases: [(&str, Box<dyn RtpTrivialPacketPacketizer>); 5] = [
            (
                "vp8",
                Box::new(RtpVp8Packetizer::with_mtu_and_ssrc(1200, 42)),
            ),
            (
                "vp9",
                Box::new(RtpVp9Packetizer::with_mtu_and_ssrc(1200, 42)),
            ),
            (
                "av1",
                Box::new(RtpAv1Packetizer::with_mtu_and_ssrc(1200, 42)),
            ),
            (
                "hevc",
                Box::new(RtpHevcPacketizer::with_mtu_and_ssrc(1200, 42)),
            ),
            ("opus", Box::new(RtpOpusPacketizer::with_ssrc(42))),
        ];
        for (codec, mut packetizer) in cases {
            let before = packetizer.rtp_header().sequence_number;
            let item = RtpPacketizerItem::Audio(RtpPacketizerAudioItem::AAC(
                RtpTrivialPacketizerAACItem {
                    access_units: vec![Bytes::from_static(b"PRIVATE_MEDIA")],
                },
            ));
            let err = packetizer.packetize(item).unwrap_err();
            let report = DiagnosticReport::capture(&err).with_fallback(err.diagnostic().unwrap());
            assert!(!format!("{err} {err:?} {report}").contains("PRIVATE_MEDIA"));
            assert!(matches!(err, RtpError::WrongPacketizer { expected } if expected == codec));
            assert_eq!(report.code(), "rtp.wrong_packetizer");
            assert!(packetizer.build().unwrap().is_empty());
            assert_eq!(packetizer.rtp_header().sequence_number, before);
        }
    }
}
