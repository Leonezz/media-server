//! RFC 2250 `MP2T` (static PT=33, 90 kHz) mux/demux bridge between `MediaFrame` and RTP packets.

use std::time::{Duration, Instant};

use media_core::MediaFrame;
use mpegts_adapter::{
    MpegTsAdapterError, MpegTsDemuxConfig, MpegTsMuxConfig, MpegTsMuxer, MpegTsStreamDemuxEngine,
    ns_to_ts_ticks_mod33,
};
use rtp_formats::{
    codec::mp2t::{MP2T_CLOCK_RATE, MP2T_STATIC_PT, Mp2tPayload, RtpMp2tPacketizer},
    packet::{
        RtpTrivialPacket,
        sequencer::{RtpTrivialSequencer, SequencerGapWatchdog},
    },
};
use sdp_formats::{
    attributes::rtpmap::RtpMap,
    session::{SDPMediaDescription, SDPMediaLine, SDPMediaProtocol, SDPMediaType, SDPRangedPort},
};
use tokio_util::bytes::BytesMut;

use crate::errors::{RtpAdapterError, RtpAdapterResult};

/// Validated SDP specification for an RFC 2250 `MP2T` RTP stream (static PT 33 or dynamic PT).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mp2tRtpSpec {
    pub payload_type: u8,
    pub clock_rate: u32,
}

impl Default for Mp2tRtpSpec {
    fn default() -> Self {
        Self {
            payload_type: MP2T_STATIC_PT,
            clock_rate: MP2T_CLOCK_RATE,
        }
    }
}

impl Mp2tRtpSpec {
    pub fn from_sdp_media(media: &SDPMediaDescription) -> Option<Self> {
        let rtpmap = media.attributes.iter().find_map(|attr| match attr {
            sdp_formats::attributes::SDPAttribute::RtpMap(map)
                if map.encoding_name.eq_ignore_ascii_case("MP2T") =>
            {
                Some(map)
            }
            _ => None,
        });
        if let Some(map) = rtpmap {
            if map.clock_rate != u64::from(MP2T_CLOCK_RATE) || map.encoding_params.is_some() {
                return None;
            }
            if !media
                .media_line
                .format
                .iter()
                .any(|f| f.parse::<u8>().ok() == Some(map.payload_type))
            {
                return None;
            }
            return Some(Self {
                payload_type: map.payload_type,
                clock_rate: MP2T_CLOCK_RATE,
            });
        }
        // RFC 3551 Table 5: static PT 33 implies MP2T/90000 even without a=rtpmap.
        if media
            .media_line
            .format
            .iter()
            .any(|f| f.parse::<u8>().ok() == Some(MP2T_STATIC_PT))
        {
            return Some(Self::default());
        }
        None
    }

    pub fn to_sdp_media(self, port: u16) -> SDPMediaDescription {
        SDPMediaDescription {
            media_line: SDPMediaLine {
                media_type: SDPMediaType::Video,
                port: SDPRangedPort { port, range: None },
                protocol: SDPMediaProtocol::RtpAvp,
                format: vec![self.payload_type.to_string()],
            },
            attributes: vec![sdp_formats::attributes::SDPAttribute::RtpMap(RtpMap {
                payload_type: self.payload_type,
                encoding_name: "MP2T".to_owned(),
                clock_rate: u64::from(self.clock_rate),
                encoding_params: None,
            })],
            ..SDPMediaDescription::default()
        }
    }
}

/// Bridges `MediaFrame` -> `MpegTsMuxer` -> RFC 2250 `RtpMp2tPacketizer`.
pub struct RtpMp2tMuxBridge {
    muxer: MpegTsMuxer,
    packetizer: RtpMp2tPacketizer,
    scratch: BytesMut,
    base_timestamp_ticks: u64,
}

impl RtpMp2tMuxBridge {
    pub fn try_new(
        mux_config: MpegTsMuxConfig,
        payload_type: u8,
        ssrc: u32,
        initial_sequence: u16,
        max_ts_packets_per_rtp: usize,
    ) -> Result<Self, BridgeError> {
        let base_timestamp_ticks = mux_config.base_timestamp_ticks;
        let muxer = MpegTsMuxer::new(mux_config)?;
        let packetizer = RtpMp2tPacketizer::try_new(
            payload_type,
            ssrc,
            initial_sequence,
            max_ts_packets_per_rtp,
        )?;
        Ok(Self {
            muxer,
            packetizer,
            scratch: BytesMut::new(),
            base_timestamp_ticks,
        })
    }

    pub fn push_frame(
        &mut self,
        frame: &MediaFrame,
        out: &mut Vec<RtpTrivialPacket>,
    ) -> Result<(), BridgeError> {
        self.scratch.clear();
        self.muxer.push_frame(frame, &mut self.scratch)?;
        if self.scratch.is_empty() {
            return Ok(());
        }
        let ts_90k =
            ns_to_ts_ticks_mod33(frame.get_decode_timestamp_ns(), self.base_timestamp_ticks).get()
                as u32;
        self.packetizer.push_ts_bytes(&self.scratch, ts_90k, out)?;
        Ok(())
    }

    pub fn flush(
        &mut self,
        rtp_timestamp_90khz: u32,
        out: &mut Vec<RtpTrivialPacket>,
    ) -> Result<(), BridgeError> {
        self.packetizer.flush(rtp_timestamp_90khz, out)?;
        Ok(())
    }
}

/// Bridges RFC 2250 `RtpTrivialPacket` -> `RtpTrivialSequencer` -> `MpegTsStreamDemuxEngine`.
pub struct RtpMp2tDemuxBridge {
    payload_type: u8,
    sequencer: RtpTrivialSequencer,
    watchdog: SequencerGapWatchdog,
    expected_seq: Option<u16>,
    demux: MpegTsStreamDemuxEngine,
}

impl RtpMp2tDemuxBridge {
    pub fn new(
        payload_type: u8,
        reorder_capacity: usize,
        gap_wait: Duration,
        demux_config: MpegTsDemuxConfig,
    ) -> Self {
        Self {
            payload_type,
            sequencer: RtpTrivialSequencer::new_realtime(reorder_capacity),
            watchdog: SequencerGapWatchdog::new(gap_wait),
            expected_seq: None,
            demux: MpegTsStreamDemuxEngine::new(demux_config),
        }
    }

    pub fn demux(&self) -> &MpegTsStreamDemuxEngine {
        &self.demux
    }

    pub fn demux_mut(&mut self) -> &mut MpegTsStreamDemuxEngine {
        &mut self.demux
    }

    pub fn next_timeout(&self) -> Option<Instant> {
        self.watchdog.next_timeout()
    }

    pub fn push_packet(
        &mut self,
        packet: RtpTrivialPacket,
        now: Instant,
        out: &mut Vec<MediaFrame>,
    ) -> Result<(), BridgeError> {
        if packet.header.payload_type() != self.payload_type {
            return Err(BridgeError::Rtp(
                rtp_formats::errors::RtpError::UnexpectedPayloadType {
                    expected: self.payload_type,
                    received: packet.header.payload_type(),
                }
                .into(),
            ));
        }
        self.sequencer.enqueue(packet)?;
        let ready = self.sequencer.try_dump();
        self.drain_ready(ready, out)?;
        let skipped = self.watchdog.observe_and_poll(now, &mut self.sequencer);
        self.drain_ready(skipped, out)
    }

    pub fn poll_timeout(
        &mut self,
        now: Instant,
        out: &mut Vec<MediaFrame>,
    ) -> Result<(), BridgeError> {
        let skipped = self.watchdog.observe_and_poll(now, &mut self.sequencer);
        self.drain_ready(skipped, out)
    }

    pub fn finish_eof(&mut self, out: &mut Vec<MediaFrame>) -> Result<(), BridgeError> {
        self.demux.finish_eof(out)?;
        Ok(())
    }

    fn drain_ready(
        &mut self,
        packets: Vec<RtpTrivialPacket>,
        out: &mut Vec<MediaFrame>,
    ) -> Result<(), BridgeError> {
        for pkt in packets {
            let seq = pkt.header.sequence_number;
            if let Some(expected) = self.expected_seq
                && seq != expected
            {
                self.demux.notify_discontinuity();
            }
            self.expected_seq = Some(seq.wrapping_add(1));
            // Validate exact N * 188 byte RFC 2250 payload before feeding the demuxer.
            let _ = Mp2tPayload::parse(pkt.payload.clone())?;
            self.demux.push_bytes(&pkt.payload, out)?;
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    #[error(transparent)]
    Rtp(#[from] RtpAdapterError),
    #[error(transparent)]
    MpegTs(#[from] MpegTsAdapterError),
}

impl From<rtp_formats::errors::RtpError> for BridgeError {
    fn from(value: rtp_formats::errors::RtpError) -> Self {
        Self::Rtp(RtpAdapterError::Rtp(value))
    }
}

impl yams_diagnostics::Diagnostic for BridgeError {
    fn diagnostic(&self) -> Option<yams_diagnostics::Reason> {
        match self {
            Self::Rtp(e) => e.diagnostic(),
            Self::MpegTs(e) => e.diagnostic(),
        }
    }
}

#[allow(dead_code)]
fn _unused(_: RtpAdapterResult<()>) {}

#[cfg(test)]
mod tests {
    use super::*;
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
    };
    use codec_h264::{
        avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
        nalu::NalUnit,
        pps::Pps,
        sps::{Sps, chroma_format_idc::ChromaFormatIdc},
    };
    use tokio_util::bytes::Bytes;
    use wire_codec::WireDecode;

    #[test]
    fn sdp_static_pt33_and_explicit_mp2t_negotiation() {
        let implicit = SDPMediaDescription {
            media_line: SDPMediaLine {
                media_type: SDPMediaType::Video,
                port: SDPRangedPort {
                    port: 5004,
                    range: None,
                },
                protocol: SDPMediaProtocol::RtpAvp,
                format: vec!["33".to_owned()],
            },
            ..SDPMediaDescription::default()
        };
        assert_eq!(
            Mp2tRtpSpec::from_sdp_media(&implicit),
            Some(Mp2tRtpSpec::default())
        );

        let dynamic = Mp2tRtpSpec {
            payload_type: 96,
            clock_rate: 90_000,
        };
        let desc = dynamic.to_sdp_media(6000);
        assert_eq!(Mp2tRtpSpec::from_sdp_media(&desc), Some(dynamic));
    }

    #[test]
    fn mp2t_rtp_bridge_reorders_and_handles_gap() {
        const SPS: &[u8] = &[
            0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00,
            0x10, 0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
        ];
        const PPS: &[u8] = &[0x68, 0xCB, 0x83, 0xCB, 0x20];
        const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];

        let sps_nal = NalUnit::decode_exact(Bytes::from_static(SPS)).unwrap();
        let pps_nal = NalUnit::decode_exact(Bytes::from_static(PPS)).unwrap();
        let avcc = AvcDecoderConfigurationRecord::try_from((
            &Sps::try_from(&sps_nal).unwrap(),
            &Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nal)).unwrap(),
        ))
        .unwrap();

        let mut mux =
            RtpMp2tMuxBridge::try_new(MpegTsMuxConfig::default(), MP2T_STATIC_PT, 0x42, 10, 1)
                .unwrap();
        let mut pkts = Vec::new();
        mux.push_frame(
            &MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::from(avcc)),
                layer_id: None,
            },
            &mut pkts,
        )
        .unwrap();
        mux.push_frame(
            &MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(0),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![NalUnit::decode_exact(Bytes::from_static(IDR)).unwrap()],
                },
            },
            &mut pkts,
        )
        .unwrap();
        mux.flush(0, &mut pkts).unwrap();
        assert!(pkts.len() >= 3);

        // Swap packets 1 and 2 (after PAT at pkt 0 initializes the realtime sequencer)
        // to exercise out-of-order reassembly.
        pkts.swap(1, 2);
        let mut demux = RtpMp2tDemuxBridge::new(
            MP2T_STATIC_PT,
            32,
            Duration::from_millis(20),
            MpegTsDemuxConfig::default(),
        );
        let now = Instant::now();
        let mut out = Vec::new();
        for p in pkts {
            demux.push_packet(p, now, &mut out).unwrap();
        }
        demux.finish_eof(&mut out).unwrap();
        assert!(out.iter().any(|f| matches!(f, MediaFrame::Video { .. })));
    }
}
