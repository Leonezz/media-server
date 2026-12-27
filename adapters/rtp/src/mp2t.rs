//! RFC 2250 `MP2T` (static PT=33, 90 kHz) mux/demux bridge between `MediaFrame` and RTP packets.

use std::time::{Duration, Instant};

use media_core::MediaFrame;
use mpegts_adapter::{
    DemuxTraceEvent, MpegTsAdapterError, MpegTsDemuxConfig, MpegTsMuxConfig, MpegTsMuxer,
    MpegTsStreamDemuxEngine, ns_to_ts_ticks_mod33,
};
use mpegts_formats::TS_PACKET_LEN;
use rtp_formats::{
    codec::mp2t::{MP2T_CLOCK_RATE, MP2T_STATIC_PT, RtpMp2tPacketizer},
    errors::RtpError,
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

use crate::{errors::RtpAdapterError, sdp::RtpTrackSpec};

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
        let selected = RtpTrackSpec::select_mp2t(media).ok()??;
        Some(Self {
            payload_type: selected.map.payload_type,
            clock_rate: MP2T_CLOCK_RATE,
        })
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
    locked_ssrc: Option<u32>,
    expected_seq: Option<u16>,
    ts_packets_received: u64,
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
            locked_ssrc: None,
            expected_seq: None,
            ts_packets_received: 0,
            demux: MpegTsStreamDemuxEngine::new(demux_config),
        }
    }

    pub fn demux(&self) -> &MpegTsStreamDemuxEngine {
        &self.demux
    }

    pub fn demux_mut(&mut self) -> &mut MpegTsStreamDemuxEngine {
        &mut self.demux
    }

    pub fn locked_ssrc(&self) -> Option<u32> {
        self.locked_ssrc
    }

    pub fn ts_packets_received(&self) -> u64 {
        self.ts_packets_received
    }

    pub fn next_timeout(&self) -> Option<Instant> {
        self.watchdog.next_timeout()
    }

    /// Push a single RTP/MP2T packet. Packets from a foreign SSRC after locking onto the
    /// active source are ignored so stray traffic cannot corrupt sequence tracking.
    pub fn push_packet(
        &mut self,
        packet: RtpTrivialPacket,
        now: Instant,
        out: &mut Vec<MediaFrame>,
    ) -> Result<(), BridgeError> {
        self.push_packet_traced(packet, now, |ev| {
            if let DemuxTraceEvent::Frame(df) = ev {
                out.push(df.frame);
            }
        })
    }

    pub fn push_packet_traced<F>(
        &mut self,
        packet: RtpTrivialPacket,
        now: Instant,
        mut on_event: F,
    ) -> Result<(), BridgeError>
    where
        F: FnMut(DemuxTraceEvent<'_>),
    {
        if packet.header.payload_type() != self.payload_type {
            return Err(BridgeError::Rtp(
                RtpError::UnexpectedPayloadType {
                    expected: self.payload_type,
                    received: packet.header.payload_type(),
                }
                .into(),
            ));
        }
        if let Some(locked) = self.locked_ssrc {
            if packet.header.ssrc != locked {
                return Ok(());
            }
        } else {
            self.locked_ssrc = Some(packet.header.ssrc);
        }
        self.sequencer.enqueue(packet)?;
        let ready = self.sequencer.try_dump();
        self.drain_ready_traced(ready, &mut on_event)?;
        let skipped = self.watchdog.observe_and_poll(now, &mut self.sequencer);
        self.drain_ready_traced(skipped, &mut on_event)
    }

    pub fn poll_timeout(
        &mut self,
        now: Instant,
        out: &mut Vec<MediaFrame>,
    ) -> Result<(), BridgeError> {
        self.poll_timeout_traced(now, |ev| {
            if let DemuxTraceEvent::Frame(df) = ev {
                out.push(df.frame);
            }
        })
    }

    pub fn poll_timeout_traced<F>(
        &mut self,
        now: Instant,
        mut on_event: F,
    ) -> Result<(), BridgeError>
    where
        F: FnMut(DemuxTraceEvent<'_>),
    {
        let skipped = self.watchdog.observe_and_poll(now, &mut self.sequencer);
        self.drain_ready_traced(skipped, &mut on_event)
    }

    pub fn finish_eof(&mut self, out: &mut Vec<MediaFrame>) -> Result<(), BridgeError> {
        self.demux.finish_eof(out)?;
        Ok(())
    }

    pub fn finish_eof_traced<F>(&mut self, on_event: F) -> Result<(), BridgeError>
    where
        F: FnMut(DemuxTraceEvent<'_>),
    {
        self.demux.finish_eof_traced(on_event)?;
        Ok(())
    }

    fn drain_ready_traced<F>(
        &mut self,
        packets: Vec<RtpTrivialPacket>,
        on_event: &mut F,
    ) -> Result<(), BridgeError>
    where
        F: FnMut(DemuxTraceEvent<'_>),
    {
        let ts_packets_received = &mut self.ts_packets_received;
        let mut record = |ev: DemuxTraceEvent<'_>| {
            if matches!(ev, DemuxTraceEvent::Packet(_)) {
                *ts_packets_received += 1;
            }
            on_event(ev);
        };
        for pkt in packets {
            let seq = pkt.header.sequence_number;
            if let Some(expected) = self.expected_seq
                && seq != expected
            {
                self.demux.notify_discontinuity_traced(&mut record)?;
            }
            self.expected_seq = Some(seq.wrapping_add(1));
            if pkt.payload.is_empty() {
                return Err(BridgeError::Rtp(RtpError::EmptyPayload.into()));
            }
            if !pkt.payload.len().is_multiple_of(TS_PACKET_LEN) {
                return Err(BridgeError::Rtp(
                    RtpError::payload_field(
                        "mp2t_payload_len",
                        pkt.payload.len(),
                        TS_PACKET_LEN,
                        (pkt.payload.len() / TS_PACKET_LEN) * TS_PACKET_LEN,
                    )
                    .into(),
                ));
            }
            self.demux.push_bytes_traced(&pkt.payload, &mut record)?;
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

impl From<RtpError> for BridgeError {
    fn from(value: RtpError) -> Self {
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

    #[test]
    fn sdp_rejects_conflicting_pt33_and_bridge_isolates_ssrc_and_counts_ts_packets() {
        let conflicting = SDPMediaDescription {
            media_line: SDPMediaLine {
                media_type: SDPMediaType::Video,
                port: SDPRangedPort {
                    port: 5004,
                    range: None,
                },
                protocol: SDPMediaProtocol::RtpAvp,
                format: vec!["33".to_owned()],
            },
            attributes: vec![sdp_formats::attributes::SDPAttribute::RtpMap(RtpMap {
                payload_type: 33,
                encoding_name: "H264".to_owned(),
                clock_rate: 90_000,
                encoding_params: None,
            })],
            ..SDPMediaDescription::default()
        };
        assert_eq!(Mp2tRtpSpec::from_sdp_media(&conflicting), None);

        // SSRC lock ignores foreign SSRC and counts true TS packets (3 per datagram here so streaming stride locks).
        let mut null_three = BytesMut::new();
        for cc in 0..3u8 {
            let pkt = mpegts_formats::TsPacket::null_packet(cc);
            wire_codec::WireEncode::encode(&pkt, &mut wire_codec::ByteWriter::new(&mut null_three))
                .unwrap();
        }
        let payload = null_three.freeze();
        let make_rtp = |ssrc: u32, seq: u16| {
            let mut hdr = rtp_formats::header::RtpHeader::default();
            hdr.set_payload_type(
                rtp_formats::header::PayloadType::try_from(MP2T_STATIC_PT).unwrap(),
            );
            hdr.ssrc = ssrc;
            hdr.sequence_number = seq;
            RtpTrivialPacket::new(hdr, payload.clone()).with_padding(0)
        };
        let mut bridge = RtpMp2tDemuxBridge::new(
            MP2T_STATIC_PT,
            16,
            Duration::from_millis(20),
            MpegTsDemuxConfig::default(),
        );
        let now = Instant::now();
        bridge
            .push_packet(make_rtp(0x1111, 1), now, &mut Vec::new())
            .unwrap();
        bridge
            .push_packet(make_rtp(0x2222, 99), now, &mut Vec::new())
            .unwrap();
        assert_eq!(bridge.locked_ssrc(), Some(0x1111));
        assert_eq!(bridge.ts_packets_received(), 3);
    }
}
