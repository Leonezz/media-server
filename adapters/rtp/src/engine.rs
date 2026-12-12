//! Pure Sans-I/O multi-codec RTP <-> `MediaFrame` track bridge engines shared across
//! RTSP (`ANNOUNCE`/`PLAY`) and WebRTC (`WHIP`/`WHEP`).

use std::time::{Duration, Instant};

use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_common::audio::{AudioConfig, AudioFormat, ChannelLayout, OpusConfig, SampleFormat};
use codec_h264::avc_decoder_configuration_record::AvcDecoderConfigurationRecord;
use media_core::MediaFrame;
use rtp_formats::{
    codec::{
        av1::{RtpAv1Fmtp, RtpAv1Packetizer, RtpAv1Sequencer},
        h264::{
            packet::{packetizer::RtpH264PacketPacketizer, sequencer::RtpH264Sequencer},
            paramters::rfc6184::RtpH264Fmtp,
        },
        hevc::{RtpHevcFmtp, RtpHevcPacketizer, RtpHevcSequencer},
        mpeg4_generic::{
            packet::{
                packetizer::RtpMpeg4GenericPacketPacketizer, sequencer::RtpMpeg4GenericSequencer,
            },
            parameters::rfc3640::RtpMpeg4Fmtp,
        },
        opus::{RtpOpusFmtp, RtpOpusPacketizer, RtpOpusSequencer},
        vp8::{RtpVp8Fmtp, RtpVp8Packetizer, RtpVp8Sequencer},
        vp9::{RtpVp9Fmtp, RtpVp9Packetizer, RtpVp9Sequencer},
    },
    packet::{
        RtpTrivialPacket,
        packetizer::RtpTrivialPacketPacketizer,
        sequencer::{RtpBufferedSequencer, RtpTrivialSequencer},
    },
    payload_types::{RtpAudioCodec, RtpCodec, RtpVideoCodec, rtp_payload_type::get_rtp_clockrate},
};
use sdp_formats::{
    attributes::{fmtp::FormatParameters, rtpmap::RtpMap},
    session::SDPMediaType,
};

use crate::{
    errors::{RtpAdapterError, RtpAdapterResult},
    extract_inband_video_config, frame_from_rtp, media_frame_to_rtp_packetizer_item,
};

#[derive(Debug, Clone, Copy)]
struct IngestGapWatchdog {
    max_wait: Duration,
    watching: Option<(u16, Instant)>,
}

impl IngestGapWatchdog {
    fn new(max_wait: Duration) -> Self {
        Self {
            max_wait,
            watching: None,
        }
    }

    #[inline]
    fn poll_timeout(&self) -> Option<Instant> {
        self.watching.map(|(_, since)| since + self.max_wait)
    }

    fn observe_and_poll(
        &mut self,
        now: Instant,
        sequencer: &mut RtpTrivialSequencer,
    ) -> Vec<RtpTrivialPacket> {
        let mut out = Vec::new();
        loop {
            match sequencer.pending_gap() {
                None => {
                    self.watching = None;
                    break;
                }
                Some(gap_seq) => match self.watching {
                    Some((watched_seq, since)) if watched_seq == gap_seq => {
                        if now.saturating_duration_since(since) >= self.max_wait {
                            out.extend(sequencer.skip_next_gap());
                            self.watching = sequencer.pending_gap().map(|next| (next, now));
                        } else {
                            break;
                        }
                    }
                    _ => {
                        self.watching = Some((gap_seq, now));
                        break;
                    }
                },
            }
        }
        out
    }
}

#[derive(Debug, Default)]
pub struct RtpIngestOutput {
    pub frames: Vec<MediaFrame>,
    /// Per-frame 32-bit RTP timestamp matching `frames` 1:1 (`None` for out-of-band SDP `fmtp` config frames).
    pub frame_rtp_timestamps: Vec<Option<u32>>,
    pub inband_config_updated: bool,
}

/// Pure Sans-I/O RTP -> `MediaFrame` track depacketization engine supporting all 7 codecs
/// (`H.264`, `HEVC`, `VP8`, `VP9`, `AV1`, `mpeg4-generic` AAC, `Opus`), sequence reordering,
/// monotonic gap-skipping watchdog, out-of-band SDP `fmtp` sequence header emission, and
/// deduplicated in-band `VideoConfig` extraction.
pub struct RtpIngestTrackEngine {
    pkt_sequencer: RtpTrivialSequencer,
    gap_watchdog: IngestGapWatchdog,
    depacketizer: Box<dyn RtpBufferedSequencer + Send>,
    clock_rate: u64,
    layer_id: Option<String>,
    first_rtp_timestamp: Option<u32>,
    timestamp_offset_ns: u64,
    pending_initial_config: Option<MediaFrame>,
    aac_channels: ChannelLayout,
    last_inband_config_sig: Option<Vec<u8>>,
    last_dimensions: Option<(u32, u32)>,
}

impl RtpIngestTrackEngine {
    pub fn from_sdp(
        media_type: SDPMediaType,
        rtpmap: &RtpMap,
        fmtp: Option<&FormatParameters>,
        reorder_capacity: usize,
        max_gap_wait: Duration,
    ) -> RtpAdapterResult<Self> {
        let clock_rate = if rtpmap.clock_rate > 0 {
            rtpmap.clock_rate
        } else {
            get_rtp_clockrate(&rtpmap.encoding_name).unwrap_or(90_000)
        };

        let (depacketizer, pending_initial_config) =
            Self::build_depacketizer_and_initial_config(media_type, rtpmap, fmtp)?;

        let aac_channels = match &pending_initial_config {
            Some(MediaFrame::AudioConfig { audio_format, .. }) => audio_format.channels,
            _ => rtpmap
                .encoding_params
                .and_then(|count| u8::try_from(count).ok())
                .map(ChannelLayout::from_count)
                .unwrap_or(ChannelLayout::Mono),
        };
        let last_dimensions = match &pending_initial_config {
            Some(MediaFrame::VideoConfig { config, .. }) => config.dimensions(),
            _ => None,
        };

        Ok(Self {
            pkt_sequencer: RtpTrivialSequencer::new_realtime(reorder_capacity.max(16)),
            gap_watchdog: IngestGapWatchdog::new(max_gap_wait),
            depacketizer,
            clock_rate,
            layer_id: None,
            first_rtp_timestamp: None,
            timestamp_offset_ns: 0,
            pending_initial_config,
            aac_channels,
            last_inband_config_sig: None,
            last_dimensions,
        })
    }

    pub fn with_layer_id(mut self, layer_id: Option<String>) -> Self {
        self.layer_id = layer_id.clone();
        if let Some(cfg) = self.pending_initial_config.take() {
            self.pending_initial_config = Some(cfg.with_video_layer(layer_id));
        }
        self
    }

    pub fn set_timestamp_offset_ns(&mut self, offset_ns: u64) {
        self.timestamp_offset_ns = offset_ns;
    }

    #[inline]
    pub fn clock_rate(&self) -> u64 {
        self.clock_rate
    }

    #[inline]
    pub fn first_rtp_timestamp(&self) -> Option<u32> {
        self.first_rtp_timestamp
    }

    #[inline]
    pub fn last_dimensions(&self) -> Option<(u32, u32)> {
        self.last_dimensions
    }

    /// Return the next monotonic deadline when a head-of-line sequence gap should be skipped.
    #[inline]
    pub fn poll_timeout(&self) -> Option<Instant> {
        self.gap_watchdog.poll_timeout()
    }

    /// Push a newly received (or RTX-recovered) RTP packet into the reorder buffer + depacketizer.
    pub fn push_rtp(
        &mut self,
        now: Instant,
        packet: RtpTrivialPacket,
    ) -> RtpAdapterResult<RtpIngestOutput> {
        let _ = self.pkt_sequencer.enqueue(packet);
        let mut ordered = self.pkt_sequencer.try_dump();
        ordered.extend(
            self.gap_watchdog
                .observe_and_poll(now, &mut self.pkt_sequencer),
        );
        Ok(self.feed_ordered_packets(ordered))
    }

    /// Advance the gap watchdog at `now`, flushing any buffered packets held behind an expired gap.
    pub fn poll_watchdog(&mut self, now: Instant) -> RtpAdapterResult<RtpIngestOutput> {
        let ordered = self
            .gap_watchdog
            .observe_and_poll(now, &mut self.pkt_sequencer);
        if ordered.is_empty() {
            return Ok(RtpIngestOutput::default());
        }
        Ok(self.feed_ordered_packets(ordered))
    }

    /// Skip sequence numbers permanently abandoned by NACK loss detection.
    pub fn mark_abandoned(&mut self, abandoned_seqs: &[u16]) -> RtpAdapterResult<RtpIngestOutput> {
        if abandoned_seqs.is_empty() {
            return Ok(RtpIngestOutput::default());
        }
        let ordered = self.pkt_sequencer.mark_abandoned(abandoned_seqs);
        if ordered.is_empty() {
            return Ok(RtpIngestOutput::default());
        }
        Ok(self.feed_ordered_packets(ordered))
    }

    fn feed_ordered_packets(&mut self, packets: Vec<RtpTrivialPacket>) -> RtpIngestOutput {
        let mut out = RtpIngestOutput::default();
        for pkt in packets {
            if let Err(err) = self.depacketizer.enqueue(pkt) {
                tracing::debug!("rtp depacketizer rejected packet: {}", err);
                continue;
            }
        }

        let ready_items = self.depacketizer.try_dump();
        if ready_items.is_empty() {
            return out;
        }

        if self.first_rtp_timestamp.is_none() {
            self.first_rtp_timestamp = Some(ready_items[0].get_presentation_timestamp_ms());
            if let Some(initial_cfg) = self.pending_initial_config.take() {
                out.frames.push(initial_cfg);
                out.frame_rtp_timestamps.push(None);
            }
        }
        let ts_base = self.first_rtp_timestamp.unwrap_or(0);

        for item in ready_items {
            let item_rtp_ts = item.get_presentation_timestamp_ms();
            if let Some((sig, config_frame)) = extract_inband_video_config(&item) {
                if let MediaFrame::VideoConfig { ref config, .. } = config_frame
                    && let Some(dims) = config.dimensions()
                {
                    self.last_dimensions = Some(dims);
                }
                let changed = self
                    .last_inband_config_sig
                    .as_ref()
                    .is_none_or(|prev| prev.as_slice() != sig.as_slice());
                if changed {
                    self.last_inband_config_sig = Some(sig);
                    out.inband_config_updated = true;
                    out.frames
                        .push(config_frame.with_video_layer(self.layer_id.clone()));
                    out.frame_rtp_timestamps.push(Some(item_rtp_ts));
                }
            }

            let mut frame = frame_from_rtp(item, ts_base, self.clock_rate, self.aac_channels)
                .with_video_layer(self.layer_id.clone());
            if self.timestamp_offset_ns > 0 {
                let shifted_pts = frame
                    .get_presentation_timestamp_ns()
                    .saturating_add(self.timestamp_offset_ns);
                let shifted_dts = frame
                    .get_decode_timestamp_ns()
                    .saturating_add(self.timestamp_offset_ns);
                frame.set_presentation_timestamp_ns(shifted_pts);
                frame.set_decode_timestamp_ns(shifted_dts);
            }
            out.frames.push(frame);
            out.frame_rtp_timestamps.push(Some(item_rtp_ts));
        }

        out
    }

    fn build_depacketizer_and_initial_config(
        media_type: SDPMediaType,
        rtpmap: &RtpMap,
        fmtp: Option<&FormatParameters>,
    ) -> RtpAdapterResult<(Box<dyn RtpBufferedSequencer + Send>, Option<MediaFrame>)> {
        let codec = rtpmap
            .encoding_name
            .parse::<RtpCodec>()
            .map_err(|_| RtpAdapterError::UnsupportedEncoding(rtpmap.encoding_name.clone()))?;
        match codec {
            RtpCodec::Video(RtpVideoCodec::H264) => {
                if !matches!(media_type, SDPMediaType::Video) {
                    return Err(RtpAdapterError::InvalidMediaConfiguration(format!(
                        "got H264 encoding on non-video media: {}",
                        media_type
                    )));
                }
                let h264_fmtp = match fmtp {
                    Some(f) => RtpH264Fmtp::try_from(f)?,
                    None => RtpH264Fmtp::default(),
                };
                let mode = h264_fmtp.packetization_mode.unwrap_or_default();
                let sps = h264_fmtp
                    .sprop_parameter_sets
                    .as_ref()
                    .and_then(|v| v.sps.clone());
                let pps = h264_fmtp
                    .sprop_parameter_sets
                    .as_ref()
                    .and_then(|v| v.pps.clone());
                let initial_cfg = if sps.is_some() && pps.is_some() {
                    AvcDecoderConfigurationRecord::try_from(&h264_fmtp)
                        .ok()
                        .map(|avcc| MediaFrame::VideoConfig {
                            timestamp_nano: 0,
                            config: Box::new(avcc.into()),
                            layer_id: None,
                        })
                } else {
                    None
                };
                let unpacker = RtpH264Sequencer::new(mode, (&h264_fmtp).into(), sps, pps);
                Ok((Box::new(unpacker), initial_cfg))
            }
            RtpCodec::Video(RtpVideoCodec::H265) => {
                if !matches!(media_type, SDPMediaType::Video) {
                    return Err(RtpAdapterError::InvalidMediaConfiguration(format!(
                        "got HEVC encoding on non-video media: {}",
                        media_type
                    )));
                }
                let initial_cfg = if let Some(f) = fmtp {
                    let parsed: RtpHevcFmtp = f.params.parse()?;
                    parsed
                        .to_video_config()?
                        .map(|cfg| MediaFrame::VideoConfig {
                            timestamp_nano: 0,
                            config: Box::new(cfg.into()),
                            layer_id: None,
                        })
                } else {
                    None
                };
                Ok((Box::new(RtpHevcSequencer::new_passthru()), initial_cfg))
            }
            RtpCodec::Video(RtpVideoCodec::Vp8) => {
                if !matches!(media_type, SDPMediaType::Video) {
                    return Err(RtpAdapterError::InvalidMediaConfiguration(format!(
                        "got VP8 encoding on non-video media: {}",
                        media_type
                    )));
                }
                if let Some(f) = fmtp {
                    let _parsed: RtpVp8Fmtp = f.params.parse()?;
                }
                Ok((Box::new(RtpVp8Sequencer::new_passthru()), None))
            }
            RtpCodec::Video(RtpVideoCodec::Vp9) => {
                if !matches!(media_type, SDPMediaType::Video) {
                    return Err(RtpAdapterError::InvalidMediaConfiguration(format!(
                        "got VP9 encoding on non-video media: {}",
                        media_type
                    )));
                }
                if let Some(f) = fmtp {
                    let _parsed: RtpVp9Fmtp = f.params.parse()?;
                }
                Ok((Box::new(RtpVp9Sequencer::new_passthru()), None))
            }
            RtpCodec::Video(RtpVideoCodec::Av1) => {
                if !matches!(media_type, SDPMediaType::Video) {
                    return Err(RtpAdapterError::InvalidMediaConfiguration(format!(
                        "got AV1 encoding on non-video media: {}",
                        media_type
                    )));
                }
                if let Some(f) = fmtp {
                    let _parsed: RtpAv1Fmtp = f.params.parse()?;
                }
                Ok((Box::new(RtpAv1Sequencer::new_passthru()), None))
            }
            RtpCodec::Audio(RtpAudioCodec::Mpeg4Generic) => {
                if !matches!(media_type, SDPMediaType::Audio) {
                    return Err(RtpAdapterError::InvalidMediaConfiguration(format!(
                        "got mpeg4-generic encoding on non-audio media: {}",
                        media_type
                    )));
                }
                let (params, initial_cfg) = if let Some(f) = fmtp {
                    let params: RtpMpeg4Fmtp = f.params.parse()?;
                    let cfg = if !params.config.is_empty() {
                        let asc = AudioSpecificConfig::try_from(&params)?;
                        let audio_format = AudioFormat::try_from(&asc)?;
                        Some(MediaFrame::AudioConfig {
                            timestamp_nano: 0,
                            audio_format,
                            config: Box::new(asc.into()),
                        })
                    } else {
                        None
                    };
                    (params, cfg)
                } else {
                    (RtpMpeg4Fmtp::default(), None)
                };
                let initial_buf = if params.max_displacement.unwrap_or(0) > 0 {
                    10
                } else {
                    1
                };
                Ok((
                    Box::new(RtpMpeg4GenericSequencer::new(params, 10_000, initial_buf)),
                    initial_cfg,
                ))
            }
            RtpCodec::Audio(RtpAudioCodec::Opus) => {
                if !matches!(media_type, SDPMediaType::Audio) {
                    return Err(RtpAdapterError::InvalidMediaConfiguration(format!(
                        "got Opus encoding on non-audio media: {}",
                        media_type
                    )));
                }
                let opus_cfg = match fmtp {
                    Some(f) => f.params.parse::<RtpOpusFmtp>()?.to_opus_config(),
                    None => OpusConfig::default(),
                };
                let initial_cfg = MediaFrame::AudioConfig {
                    timestamp_nano: 0,
                    audio_format: AudioFormat {
                        sample_rate: opus_cfg.sample_rate,
                        sample_format: SampleFormat::S16,
                        channels: opus_cfg.channels,
                    },
                    config: Box::new(AudioConfig::Opus(opus_cfg)),
                };
                Ok((
                    Box::new(RtpOpusSequencer::new_passthru()),
                    Some(initial_cfg),
                ))
            }
        }
    }
}

/// Pure Sans-I/O `MediaFrame` -> RTP packetization engine supporting all 7 codecs
/// (`H.264`, `HEVC`, `VP8`, `VP9`, `AV1`, `mpeg4-generic` AAC, `Opus`).
pub struct RtpEgressTrackEngine {
    packetizer: Box<dyn RtpTrivialPacketPacketizer + Send>,
    ssrc: u32,
    payload_type: u8,
    clock_rate: u64,
}

impl RtpEgressTrackEngine {
    pub fn from_sdp(
        ssrc: u32,
        rtpmap: &RtpMap,
        fmtp: Option<&FormatParameters>,
        mtu: usize,
    ) -> RtpAdapterResult<Self> {
        let mtu = mtu.max(256);
        let payload_type = rtp_formats::header::PayloadType::try_from(rtpmap.payload_type)?;
        let clock_rate = if rtpmap.clock_rate > 0 {
            rtpmap.clock_rate
        } else {
            get_rtp_clockrate(&rtpmap.encoding_name).unwrap_or(90_000)
        };

        let codec = rtpmap
            .encoding_name
            .parse::<RtpCodec>()
            .map_err(|_| RtpAdapterError::UnsupportedEncoding(rtpmap.encoding_name.clone()))?;
        let packetizer: Box<dyn RtpTrivialPacketPacketizer + Send> = match codec {
            RtpCodec::Video(RtpVideoCodec::H264) => {
                let mode = match fmtp {
                    Some(f) => RtpH264Fmtp::try_from(f)?
                        .packetization_mode
                        .unwrap_or_default(),
                    None => Default::default(),
                };
                let mut p = RtpH264PacketPacketizer::new(mtu, mode, ssrc);
                let mut hdr = p.rtp_header().clone();
                hdr.set_payload_type(payload_type);
                p.set_rtp_header(hdr);
                Box::new(p)
            }
            RtpCodec::Video(RtpVideoCodec::H265) => {
                if let Some(f) = fmtp {
                    let _parsed: RtpHevcFmtp = f.params.parse()?;
                }
                Box::new(RtpHevcPacketizer::new(mtu, ssrc, payload_type))
            }
            RtpCodec::Video(RtpVideoCodec::Vp8) => {
                if let Some(f) = fmtp {
                    let _parsed: RtpVp8Fmtp = f.params.parse()?;
                }
                Box::new(RtpVp8Packetizer::new(mtu, ssrc, payload_type))
            }
            RtpCodec::Video(RtpVideoCodec::Vp9) => {
                if let Some(f) = fmtp {
                    let _parsed: RtpVp9Fmtp = f.params.parse()?;
                }
                Box::new(RtpVp9Packetizer::new(mtu, ssrc, payload_type))
            }
            RtpCodec::Video(RtpVideoCodec::Av1) => {
                if let Some(f) = fmtp {
                    let _parsed: RtpAv1Fmtp = f.params.parse()?;
                }
                Box::new(RtpAv1Packetizer::new(mtu, ssrc, payload_type))
            }
            RtpCodec::Audio(RtpAudioCodec::Mpeg4Generic) => {
                let aac_fmtp = match fmtp {
                    Some(f) => f.params.parse::<RtpMpeg4Fmtp>()?,
                    None => RtpMpeg4Fmtp::default(),
                };
                Box::new(
                    RtpMpeg4GenericPacketPacketizer::new(mtu, aac_fmtp, ssrc)
                        .with_payload_type_and_clockrate(payload_type, clock_rate),
                )
            }
            RtpCodec::Audio(RtpAudioCodec::Opus) => {
                if let Some(f) = fmtp {
                    let _parsed: RtpOpusFmtp = f.params.parse()?;
                }
                Box::new(RtpOpusPacketizer::with_ssrc_and_payload_type(
                    ssrc,
                    payload_type,
                ))
            }
        };

        Ok(Self {
            packetizer,
            ssrc,
            payload_type: payload_type.into(),
            clock_rate,
        })
    }

    #[inline]
    pub fn ssrc(&self) -> u32 {
        self.ssrc
    }

    #[inline]
    pub fn payload_type(&self) -> u8 {
        self.payload_type
    }

    #[inline]
    pub fn clock_rate(&self) -> u64 {
        self.clock_rate
    }

    /// Cache out-of-band `MediaFrame::VideoConfig` sequence headers (`SPS`/`PPS`/`VPS`/AV1 `SequenceHeader`)
    /// inside the underlying codec packetizer without emitting packets or advancing RTP sequence numbers.
    pub fn cache_config(&mut self, frame: MediaFrame) -> RtpAdapterResult<()> {
        if let Some(item) = media_frame_to_rtp_packetizer_item(frame) {
            self.packetizer.packetize(item)?;
        }
        Ok(())
    }

    /// Packetize a single `MediaFrame` into zero or more ready-to-send `RtpTrivialPacket`s.
    pub fn packetize_frame(
        &mut self,
        frame: MediaFrame,
    ) -> RtpAdapterResult<Vec<RtpTrivialPacket>> {
        self.packetizer
            .set_frame_timestamp(frame.get_presentation_timestamp_ms());
        let Some(item) = media_frame_to_rtp_packetizer_item(frame) else {
            return Ok(Vec::new());
        };
        self.packetizer.packetize(item)?;
        Ok(self.packetizer.build()?)
    }
}

#[cfg(test)]
mod tests {
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{AudioCodecCommon, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate},
        video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
    };
    use tokio_util::bytes::Bytes;

    use super::*;

    #[test]
    fn vp8_egress_to_ingest_roundtrip_extracts_inband_video_config_and_reorders_packets() {
        let t0 = Instant::now();
        let rtpmap = RtpMap {
            payload_type: 98,
            encoding_name: iana_formats::media_types::SUBTYPE_VP8.to_owned(),
            clock_rate: 90_000,
            encoding_params: None,
        };

        let mut egress = RtpEgressTrackEngine::from_sdp(0x1234_5678, &rtpmap, None, 300).unwrap();
        let mut ingest = RtpIngestTrackEngine::from_sdp(
            SDPMediaType::Video,
            &rtpmap,
            None,
            64,
            Duration::from_millis(120),
        )
        .unwrap();

        // Build a 700-byte VP8 keyframe (320x240) so MTU=300 splits it across 3 RTP packets!
        let mut raw_vp8 = vec![0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00];
        raw_vp8.resize(700, 0x55);
        let keyframe = MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(100),
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::from(raw_vp8.clone()),
            },
        };

        let pkts = egress.packetize_frame(keyframe).unwrap();
        assert_eq!(pkts.len(), 3);
        assert!(pkts.iter().all(|p| p.header.payload_type() == 98));

        // Deliver packet 0, then packet 2 out-of-order (creating a gap at packet 1), then packet 1!
        let out0 = ingest.push_rtp(t0, pkts[0].clone()).unwrap();
        assert!(out0.frames.is_empty());

        let out2 = ingest
            .push_rtp(t0 + Duration::from_millis(5), pkts[2].clone())
            .unwrap();
        assert!(out2.frames.is_empty());
        assert_eq!(ingest.poll_timeout(), Some(t0 + Duration::from_millis(125)));

        let out1 = ingest
            .push_rtp(t0 + Duration::from_millis(10), pkts[1].clone())
            .unwrap();
        assert!(ingest.poll_timeout().is_none());
        assert!(out1.inband_config_updated);
        // Must emit deduplicated in-band VideoConfig(320x240) + reassembled VP8 KeyFrame!
        assert_eq!(out1.frames.len(), 2);
        assert!(matches!(out1.frames[0], MediaFrame::VideoConfig { .. }));
        assert_eq!(ingest.last_dimensions(), Some((320, 240)));
        match &out1.frames[1] {
            MediaFrame::Video {
                frame_info,
                payload: VideoFrameUnit::Vp8 { frame },
            } => {
                assert_eq!(frame_info.codec_id, VideoCodecCommon::VP8);
                assert_eq!(frame_info.frame_type, FrameType::KeyFrame);
                assert_eq!(frame.as_ref(), raw_vp8.as_slice());
            }
            other => panic!("expected VP8 MediaFrame::Video, got {other:?}"),
        }
    }

    #[test]
    fn opus_egress_to_ingest_emits_initial_audio_config_and_watchdog_skips_lost_packet() {
        let t0 = Instant::now();
        let rtpmap = RtpMap {
            payload_type: 111,
            encoding_name: iana_formats::media_types::SUBTYPE_OPUS.to_owned(),
            clock_rate: 48_000,
            encoding_params: Some(2),
        };

        let mut egress = RtpEgressTrackEngine::from_sdp(0xABCD_EF01, &rtpmap, None, 1200).unwrap();
        let mut ingest = RtpIngestTrackEngine::from_sdp(
            SDPMediaType::Audio,
            &rtpmap,
            None,
            64,
            Duration::from_millis(100),
        )
        .unwrap();

        let make_opus = |ts_ms: u64, byte: u8| MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                ts_ms * 1_000_000,
            ),
            payload: Bytes::from(vec![0xF8, byte, 0xFE]),
        };

        let p0 = egress.packetize_frame(make_opus(0, 1)).unwrap().remove(0);
        let _p1_lost = egress.packetize_frame(make_opus(20, 2)).unwrap().remove(0);
        let p2 = egress.packetize_frame(make_opus(40, 3)).unwrap().remove(0);

        // First packet emits initial Opus AudioConfig + Audio frame #1
        let out0 = ingest.push_rtp(t0, p0).unwrap();
        assert_eq!(out0.frames.len(), 2);
        assert!(matches!(out0.frames[0], MediaFrame::AudioConfig { .. }));
        assert!(matches!(out0.frames[1], MediaFrame::Audio { .. }));

        // p1 is permanently lost; p2 arrives at t0 + 20ms and opens a gap watchdog
        let out2_early = ingest.push_rtp(t0 + Duration::from_millis(20), p2).unwrap();
        assert!(out2_early.frames.is_empty());
        let deadline = ingest.poll_timeout().expect("gap watchdog armed");
        assert_eq!(deadline, t0 + Duration::from_millis(120));

        // Deterministic timer poll at deadline flushes p2 without waiting for more packets!
        let flushed = ingest.poll_watchdog(deadline).unwrap();
        assert_eq!(flushed.frames.len(), 1);
        assert_eq!(
            flushed.frames[0].get_presentation_timestamp_ns(),
            40_000_000
        );
    }
}
