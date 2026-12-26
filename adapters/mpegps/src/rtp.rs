//! GB/T 28181 / RFC 2250 `MP2P` RTP packetization, depacketization, and RFC 4571 TCP framing.

use bytes::{Bytes, BytesMut};
use media_core::MediaFrame;
use mpegps_formats::{START_CODE_PREFIX, stream_id};
use rtp_formats::{
    header::{PayloadType, RtpHeaderBuilder},
    packet::RtpTrivialPacket,
};
use wire_codec::WireEncode;

use crate::{
    demux::MpegPsDemuxer,
    errors::{MpegPsAdapterError, MpegPsAdapterResult},
};

pub const DEFAULT_MAX_RTP_PAYLOAD_LEN: usize = 1_400;
const MAX_RFC4571_FRAME_BYTES: usize = 65_535;
const MAX_RFC4571_BUFFER_BYTES: usize = 256 * 1024;

/// Splits complete MPEG-PS Packs into MTU-sized RTP packets (`PT=96` default, 90 kHz clock).
pub struct PsRtpPacketizer {
    payload_type: PayloadType,
    ssrc: u32,
    seq: u16,
    max_payload_len: usize,
}

impl PsRtpPacketizer {
    pub fn try_new(
        payload_type: u8,
        ssrc: u32,
        initial_seq: u16,
        max_payload_len: usize,
    ) -> MpegPsAdapterResult<Self> {
        if max_payload_len == 0 || max_payload_len > MAX_RFC4571_FRAME_BYTES - 12 {
            return Err(MpegPsAdapterError::InvalidMaxPayloadLen {
                len: max_payload_len,
            });
        }
        let payload_type = PayloadType::try_from(payload_type)?;
        Ok(Self {
            payload_type,
            ssrc,
            seq: initial_seq,
            max_payload_len,
        })
    }

    pub fn packetize(
        &mut self,
        ps_pack: &Bytes,
        rtp_timestamp_90k: u32,
    ) -> MpegPsAdapterResult<Vec<RtpTrivialPacket>> {
        if ps_pack.is_empty() {
            return Ok(Vec::new());
        }
        let mut packets = Vec::with_capacity(ps_pack.len().div_ceil(self.max_payload_len));
        let mut offset = 0usize;
        while offset < ps_pack.len() {
            let end = (offset + self.max_payload_len).min(ps_pack.len());
            let marker = end == ps_pack.len();
            let header = RtpHeaderBuilder::new(self.payload_type)
                .ssrc(self.ssrc)
                .sequence_number(self.seq)
                .timestamp(rtp_timestamp_90k)
                .marker(marker)
                .build();
            self.seq = self.seq.wrapping_add(1);
            packets.push(RtpTrivialPacket::new(header, ps_pack.slice(offset..end)));
            offset = end;
        }
        Ok(packets)
    }
}

/// Reassembles GB/T 28181 PS-RTP packets into [`MediaFrame`]s, discarding corrupt partial AUs on loss.
pub struct PsRtpDepacketizer {
    demuxer: MpegPsDemuxer,
    expected_seq: Option<u16>,
    assembly: Assembly,
    dropped_packets: u64,
}

enum Assembly {
    Start,
    Receiving(u32),
    AwaitPack,
}

impl Default for PsRtpDepacketizer {
    fn default() -> Self {
        Self::new()
    }
}

impl PsRtpDepacketizer {
    pub fn new() -> Self {
        Self {
            demuxer: MpegPsDemuxer::new(),
            expected_seq: None,
            assembly: Assembly::Start,
            dropped_packets: 0,
        }
    }

    pub fn dropped_packets(&self) -> u64 {
        self.dropped_packets
    }

    /// Append committed frames even if a later record in this packet fails.
    /// After a failure resume only at a new pack, just as after packet loss.
    pub fn push_packet(
        &mut self,
        packet: &RtpTrivialPacket,
        out: &mut Vec<MediaFrame>,
    ) -> MpegPsAdapterResult<()> {
        let seq = packet.header.sequence_number;
        if self.expected_seq.is_some_and(|expected| expected != seq) {
            self.resynchronize();
            self.dropped_packets = self.dropped_packets.saturating_add(1);
        }
        self.expected_seq = Some(seq.wrapping_add(1));
        let result = self.assemble(packet, out);
        if result.is_err() {
            self.resynchronize();
        }
        result
    }

    fn resynchronize(&mut self) {
        self.demuxer.reset_partial();
        self.assembly = Assembly::AwaitPack;
    }

    fn assemble(
        &mut self,
        packet: &RtpTrivialPacket,
        out: &mut Vec<MediaFrame>,
    ) -> MpegPsAdapterResult<()> {
        let ts = packet.header.timestamp;
        let mut payload = packet.payload.as_ref();
        match self.assembly {
            Assembly::AwaitPack => {
                let Some(pos) = find_pack_header(payload) else {
                    return Ok(());
                };
                payload = &payload[pos..];
            }
            Assembly::Receiving(previous) if previous != ts => {
                out.extend(self.demuxer.finish_access_unit()?);
            }
            Assembly::Start | Assembly::Receiving(_) => {}
        }
        self.assembly = Assembly::Receiving(ts);
        self.demuxer.push(payload, out)?;
        if packet.header.marker {
            out.extend(self.demuxer.finish_access_unit()?);
        }
        Ok(())
    }

    pub fn flush_eof(&mut self) -> MpegPsAdapterResult<Vec<MediaFrame>> {
        self.demuxer.flush_eof()
    }
}

fn find_pack_header(data: &[u8]) -> Option<usize> {
    data.windows(4)
        .position(|w| w[..3] == START_CODE_PREFIX && w[3] == stream_id::PACK_HEADER)
}

/// RFC 4571 2-byte big-endian length-prefix framer for RTP over TCP (`TCP/RTP/AVP`).
pub struct Rfc4571Framer {
    buf: BytesMut,
}

impl Default for Rfc4571Framer {
    fn default() -> Self {
        Self::new()
    }
}

impl Rfc4571Framer {
    pub fn new() -> Self {
        Self {
            buf: BytesMut::new(),
        }
    }

    pub fn encode_bytes(payload: &[u8]) -> MpegPsAdapterResult<Bytes> {
        let len =
            u16::try_from(payload.len()).map_err(|_| MpegPsAdapterError::InvalidRfc4571Length {
                len: payload.len(),
                max: MAX_RFC4571_FRAME_BYTES,
            })?;
        let mut out = BytesMut::with_capacity(2 + payload.len());
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(payload);
        Ok(out.freeze())
    }

    pub fn encode_rtp_packet(packet: &RtpTrivialPacket) -> MpegPsAdapterResult<Bytes> {
        let raw = packet.encode_to_bytes()?;
        Self::encode_bytes(&raw)
    }

    pub fn push(&mut self, data: &[u8]) -> MpegPsAdapterResult<Vec<Bytes>> {
        if self.buf.len().saturating_add(data.len()) > MAX_RFC4571_BUFFER_BYTES {
            return Err(MpegPsAdapterError::BufferLimitExceeded {
                len: self.buf.len().saturating_add(data.len()),
                limit: MAX_RFC4571_BUFFER_BYTES,
            });
        }
        self.buf.extend_from_slice(data);
        let mut frames = Vec::new();
        while self.buf.len() >= 2 {
            let len = usize::from(u16::from_be_bytes([self.buf[0], self.buf[1]]));
            if len == 0 {
                return Err(MpegPsAdapterError::InvalidRfc4571Length {
                    len: 0,
                    max: MAX_RFC4571_FRAME_BYTES,
                });
            }
            if self.buf.len() < 2 + len {
                break;
            }
            let _ = self.buf.split_to(2);
            frames.push(self.buf.split_to(len).freeze());
        }
        Ok(frames)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MpegPsDemuxer, MpegPsMuxer};
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{
            AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, G711Config, SampleFormat,
            SampleRate,
        },
        video::{
            H264VideoConfig, HevcVideoConfig, VideoCodecCommon, VideoConfig, VideoFrameInfo,
            VideoFrameUnit,
        },
    };
    use codec_h264::{
        avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
        nalu::NalUnit,
        pps::Pps,
        sps::{Sps, chroma_format_idc::ChromaFormatIdc},
    };
    use codec_hevc::{
        hvcc::HevcDecoderConfigurationRecord,
        nalu::{HevcNalUnit, HevcNaluHeader},
        params::{HevcPps, HevcSps, HevcVps},
    };
    use wire_codec::WireDecode;

    const H264_SPS: &[u8] = &[
        0x67, 0x42, 0xc0, 0x1e, 0xd9, 0x01, 0xe0, 0x8f, 0xeb, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00,
        0x10, 0x00, 0x00, 0x03, 0x03, 0xc0, 0xf1, 0x62, 0xea,
    ];
    const H264_PPS: &[u8] = &[0x68, 0xce, 0x38, 0x80];
    const H264_IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x33, 0xff];

    fn make_h264_config() -> MediaFrame {
        let sps_n = NalUnit::decode_exact(Bytes::from_static(H264_SPS)).unwrap();
        let pps_n = NalUnit::decode_exact(Bytes::from_static(H264_PPS)).unwrap();
        let sps = Sps::try_from(&sps_n).unwrap();
        let chroma = sps
            .profile_idc_related
            .as_ref()
            .map_or(ChromaFormatIdc::Chroma420, |r| r.chroma_format_idc);
        let pps = Pps::try_from((chroma, &pps_n)).unwrap();
        let avcc = AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap();
        MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::H264(Box::new(H264VideoConfig {
                sps: Some(sps),
                pps: Some(pps),
                sps_ext: None,
                avc_decoder_configuration_record: Some(avcc),
            }))),
            layer_id: None,
        }
    }

    #[test]
    fn mux_demux_roundtrip_h264_g711a_oversized_keyframe_and_wrap() {
        let mut muxer = MpegPsMuxer::new().with_base_ticks((1u64 << 33) - 900);
        let mut demuxer = MpegPsDemuxer::new();
        let mut all = Vec::new();
        assert!(muxer.mux_frame(&make_h264_config()).unwrap().is_empty());
        assert!(
            muxer
                .mux_frame(
                    &MediaFrame::audio_config(0, AudioConfig::G711(G711Config::pcma())).unwrap()
                )
                .unwrap()
                .is_empty()
        );
        // Oversized IDR > 64 KiB forcing multi-PES split within one Pack.
        let mut big_idr = vec![0x65, 0x88, 0x84, 0x00];
        big_idr.resize(72_000, 0xAB);
        let idr_nalu = NalUnit::decode_exact(Bytes::from(big_idr)).unwrap();
        let key_pack = muxer
            .mux_frame(&MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(0),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![idr_nalu],
                },
            })
            .unwrap();
        let audio_pack = muxer
            .mux_frame(&MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::G711ALawLogarithmicPCM,
                    FrameType::KeyFrame,
                    SampleRate::Hz8000,
                    SampleFormat::U8,
                    ChannelLayout::Mono,
                    20_000_000,
                ),
                payload: Bytes::from(vec![0xD5u8; 160]),
            })
            .unwrap();
        let p_pack = muxer
            .mux_frame(&MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::CodedFrames,
                    MediaFrameTimestamp::with_timestamp_ms(40),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![
                        NalUnit::decode_exact(Bytes::from_static(&[0x41, 0x9A, 0x01])).unwrap(),
                    ],
                },
            })
            .unwrap();

        demuxer.push(&key_pack, &mut all).unwrap();
        demuxer.push(&audio_pack, &mut all).unwrap();
        demuxer.push(&p_pack, &mut all).unwrap();
        all.extend(demuxer.flush_eof().unwrap());

        assert!(
            all.iter()
                .any(|f| matches!(f, MediaFrame::VideoConfig { .. }))
        );
        assert!(
            all.iter()
                .any(|f| matches!(f, MediaFrame::AudioConfig { .. }))
        );
        let videos: Vec<_> = all
            .iter()
            .filter_map(|f| match f {
                MediaFrame::Video {
                    frame_info,
                    payload: VideoFrameUnit::H264 { nal_units },
                } => Some((frame_info, nal_units)),
                _ => None,
            })
            .collect();
        assert_eq!(videos.len(), 2);
        assert!(matches!(videos[0].0.frame_type, FrameType::KeyFrame));
        assert_eq!(videos[0].1[0].encoded_len(), 72_000);
        // 40 ms across 33-bit wraparound must stay monotonic.
        assert!(
            videos[1].0.timestamp.dts() >= 39_000_000 && videos[1].0.timestamp.dts() <= 41_000_000
        );
        assert!(
            all.iter()
                .any(|f| matches!(f, MediaFrame::Audio { payload, .. } if payload.len() == 160))
        );
    }

    #[test]
    fn timestamp_boundary_commits_before_a_bad_packet_and_waits_for_a_clean_pack() {
        use mpegps_formats::{PsPesPacket, PtsDtsFlags};
        let mut muxer = MpegPsMuxer::new();
        muxer.mux_frame(&make_h264_config()).unwrap();
        let pack = muxer
            .mux_frame(&MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(0),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![NalUnit::decode_exact(Bytes::from_static(H264_IDR)).unwrap()],
                },
            })
            .unwrap();
        let bad = PsPesPacket {
            stream_id: stream_id::AUDIO_MIN,
            pes_packet_length: 0,
            pts_dts_flags: PtsDtsFlags::None,
            pts: None,
            dts: None,
            payload: Bytes::from_static(&[0xff, 0xf1, 0x4c, 0x80, 0, 0xff, 0xfc]),
        }
        .encode_to_bytes()
        .unwrap();
        let mut packetizer = PsRtpPacketizer::try_new(96, 42, 0, 1200).unwrap();
        let mut packet = |data: &Bytes, timestamp| {
            let mut packets = packetizer.packetize(data, timestamp).unwrap();
            assert_eq!(packets.len(), 1);
            packets.pop().unwrap()
        };
        let mut demux = PsRtpDepacketizer::new();
        let mut frames = Vec::new();
        let mut first = packet(&pack, 0);
        first.header.marker = false;
        demux.push_packet(&first, &mut frames).unwrap();
        assert!(frames.is_empty());
        // The new timestamp completes the older picture. The broken PES
        // and any buffered suffix of this packet cannot enter the next AU.
        let broken = [bad.as_ref(), &pack].concat().into();
        assert!(matches!(
            demux.push_packet(&packet(&broken, 3600), &mut frames),
            Err(MpegPsAdapterError::CorruptAdts { .. })
        ));
        assert!(matches!(
            frames.as_slice(),
            [MediaFrame::VideoConfig { .. }, MediaFrame::Video { .. }]
        ));
        frames.clear();
        demux.push_packet(&packet(&bad, 3600), &mut frames).unwrap();
        assert!(frames.is_empty());
        demux
            .push_packet(&packet(&pack, 7200), &mut frames)
            .unwrap();
        assert!(matches!(frames.as_slice(), [MediaFrame::Video { .. }]));
        assert_eq!(demux.dropped_packets(), 0);
    }

    #[test]
    fn ps_rtp_roundtrip_and_sequence_loss_recovery() {
        let mut muxer = MpegPsMuxer::new();
        let _ = muxer.mux_frame(&make_h264_config()).unwrap();
        let mut big = vec![0x65, 0x88, 0x84, 0x00];
        big.resize(4_000, 0x33);
        let pack1 = muxer
            .mux_frame(&MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(0),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![NalUnit::decode_exact(Bytes::from(big)).unwrap()],
                },
            })
            .unwrap();
        let pack2 = muxer
            .mux_frame(&MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(40),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![NalUnit::decode_exact(Bytes::from_static(H264_IDR)).unwrap()],
                },
            })
            .unwrap();

        let mut pktzr = PsRtpPacketizer::try_new(96, 0x0102_0304, 100, 1200).unwrap();
        let p1 = pktzr.packetize(&pack1, 0).unwrap();
        let p2 = pktzr.packetize(&pack2, 3600).unwrap();
        assert!(p1.len() >= 3);
        assert!(p1.last().unwrap().header.marker);

        let mut depkt = PsRtpDepacketizer::new();
        let mut frames = Vec::new();
        // Drop middle packet of pack1 to simulate RTP loss.
        depkt.push_packet(&p1[0], &mut frames).unwrap();
        depkt.push_packet(p1.last().unwrap(), &mut frames).unwrap();
        assert_eq!(depkt.dropped_packets(), 1);
        // No corrupted video frame should be emitted for pack1.
        assert!(!frames.iter().any(|f| matches!(f, MediaFrame::Video { .. })));

        for p in &p2 {
            depkt.push_packet(p, &mut frames).unwrap();
        }
        let videos: Vec<_> = frames
            .iter()
            .filter(|f| matches!(f, MediaFrame::Video { .. }))
            .collect();
        assert_eq!(videos.len(), 1);
    }

    #[test]
    fn rfc4571_framer_incremental_split_decode() {
        let payload = b"rtp-over-tcp-frame";
        let wire = Rfc4571Framer::encode_bytes(payload).unwrap();
        let mut framer = Rfc4571Framer::new();
        let mut out = Vec::new();
        for chunk in wire.chunks(3) {
            out.extend(framer.push(chunk).unwrap());
        }
        assert_eq!(out, vec![Bytes::from_static(payload)]);
    }

    #[test]
    fn mux_demux_roundtrip_hevc_and_g711u() {
        let vps_b = Bytes::from_static(&[
            0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00,
            0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x5d, 0xac, 0x09,
        ]);
        let sps_b = Bytes::from_static(&[
            0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00,
            0x00, 0x03, 0x00, 0x5d, 0xa0, 0x02, 0x80, 0x80, 0x2d, 0x16, 0x59, 0x59, 0xa4, 0x93,
            0x2b, 0xc0, 0x5a, 0x70, 0x80, 0x00, 0x01, 0xf4, 0x00, 0x00, 0x3a, 0x98, 0x04,
        ]);
        let pps_b = Bytes::from_static(&[0x44, 0x01, 0xc1, 0x72, 0xb4, 0x62, 0x40]);
        let vps_n = HevcNalUnit::new(
            HevcNaluHeader::from_bytes([vps_b[0], vps_b[1]]).unwrap(),
            vps_b.slice(2..),
        );
        let sps_n = HevcNalUnit::new(
            HevcNaluHeader::from_bytes([sps_b[0], sps_b[1]]).unwrap(),
            sps_b.slice(2..),
        );
        let pps_n = HevcNalUnit::new(
            HevcNaluHeader::from_bytes([pps_b[0], pps_b[1]]).unwrap(),
            pps_b.slice(2..),
        );
        let vps = HevcVps::from_nalu(&vps_n).unwrap();
        let sps = HevcSps::from_nalu(&sps_n).unwrap();
        let pps = HevcPps::from_nalu(&pps_n).unwrap();
        let hvcc = HevcDecoderConfigurationRecord::try_from_parameter_sets(
            vec![vps_b],
            vec![sps_b],
            vec![pps_b],
            &sps,
        )
        .unwrap();
        let vcfg = MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::Hevc(Box::new(HevcVideoConfig {
                vps: Some(vps),
                sps: Some(sps),
                pps: Some(pps),
                hvcc: Some(hvcc),
            }))),
            layer_id: None,
        };
        let mut muxer = MpegPsMuxer::new();
        let _ = muxer.mux_frame(&vcfg).unwrap();
        let _ = muxer
            .mux_frame(&MediaFrame::audio_config(0, AudioConfig::G711(G711Config::pcmu())).unwrap())
            .unwrap();
        let idr = HevcNalUnit::new(
            HevcNaluHeader::from_bytes([0x26, 0x01]).unwrap(),
            Bytes::from_static(&[0xAF, 0x01, 0x02]),
        );
        let vp = muxer
            .mux_frame(&MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::HEVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(0),
                ),
                payload: VideoFrameUnit::Hevc {
                    nal_units: vec![idr],
                },
            })
            .unwrap();
        let ap = muxer
            .mux_frame(&MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::G711MULawLogarithmicPCM,
                    FrameType::KeyFrame,
                    SampleRate::Hz8000,
                    SampleFormat::U8,
                    ChannelLayout::Mono,
                    0,
                ),
                payload: Bytes::from(vec![0xFFu8; 160]),
            })
            .unwrap();
        let mut demuxer = MpegPsDemuxer::new();
        let mut out = Vec::new();
        demuxer.push(&vp, &mut out).unwrap();
        demuxer.push(&ap, &mut out).unwrap();
        out.extend(demuxer.flush_eof().unwrap());
        assert!(out.iter().any(|f| matches!(f, MediaFrame::VideoConfig { config, .. } if matches!(config.as_ref(), VideoConfig::Hevc(_)))));
        assert!(out.iter().any(|f| matches!(f, MediaFrame::Video { frame_info, .. } if frame_info.codec_id == VideoCodecCommon::HEVC)));
        assert!(out.iter().any(|f| matches!(f, MediaFrame::Audio { frame_info, .. } if frame_info.codec_id == AudioCodecCommon::G711MULawLogarithmicPCM)));
    }

    #[test]
    fn mux_demux_roundtrip_h264_and_aac_adts() {
        use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
        let asc = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap();
        let mut muxer = MpegPsMuxer::new();
        let _ = muxer.mux_frame(&make_h264_config()).unwrap();
        let _ = muxer
            .mux_frame(&MediaFrame::audio_config(0, AudioConfig::AAC(Box::new(asc))).unwrap())
            .unwrap();
        let vp = muxer
            .mux_frame(&MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(0),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![NalUnit::decode_exact(Bytes::from_static(H264_IDR)).unwrap()],
                },
            })
            .unwrap();
        let ap = muxer
            .mux_frame(&MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::AAC,
                    FrameType::KeyFrame,
                    SampleRate::Hz48000,
                    SampleFormat::F32,
                    ChannelLayout::Stereo,
                    0,
                ),
                payload: Bytes::from_static(&[0x21, 0x10, 0x05, 0x00, 0x01, 0x02]),
            })
            .unwrap();
        let mut demuxer = MpegPsDemuxer::new();
        let mut out = Vec::new();
        demuxer.push(&vp, &mut out).unwrap();
        demuxer.push(&ap, &mut out).unwrap();
        out.extend(demuxer.flush_eof().unwrap());
        assert!(out.iter().any(|f| matches!(f, MediaFrame::AudioConfig { config, .. } if matches!(config.as_ref(), AudioConfig::AAC(_)))));
        assert!(out.iter().any(|f| matches!(f, MediaFrame::Audio { frame_info, payload } if frame_info.codec_id == AudioCodecCommon::AAC && payload.len() == 6)));
    }
}
