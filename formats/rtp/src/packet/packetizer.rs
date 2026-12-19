use tokio_util::bytes::Bytes;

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
    use crate::{errors::RtpError, header::RtpHeader, packet::RtpTrivialPacket};
    use codec_h264::nalu::NalUnit;
    use codec_hevc::nalu::HevcNalUnit;
    use tokio_util::bytes::Bytes;

    #[derive(Debug)]
    pub struct RtpTrivialPacketizerH264Item {
        pub nalus: Vec<NalUnit>,
    }

    #[derive(Debug)]
    pub struct RtpTrivialPacketizerHevcItem {
        pub nalus: Vec<HevcNalUnit>,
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
        Av1(RtpTrivialPacketizerAv1Item),
        Vp8(RtpTrivialPacketizerVp8Item),
        Vp9(RtpTrivialPacketizerVp9Item),
    }

    #[derive(Debug)]
    pub enum RtpPacketizerAudioItem {
        AAC(RtpTrivialPacketizerAACItem),
        Opus(RtpTrivialPacketizerOpusItem),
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
