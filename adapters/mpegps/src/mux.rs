//! MPEG-2 Program Stream (`PS`) muxer converting [`MediaFrame`]s into PS Packs.

use bytes::{Bytes, BytesMut};
use codec_aac::adts::AdtsConfig;
use codec_common::{
    FrameType,
    audio::{AudioCodecCommon, AudioConfig, G711Law},
    video::{VideoConfig, VideoFrameUnit},
};
use media_core::MediaFrame;
use mpegps_formats::{
    ProgramStreamMap, PsPackHeader, PsPesPacket, PsStreamBound, PsSystemHeader, ScrClock,
    stream_id, stream_type,
};
use wire_codec::{ByteWriter, WireEncode};

use crate::{
    errors::{MpegPsAdapterError, MpegPsAdapterResult},
    ns_to_ps_ticks,
};

/// Maximum single PES packet payload before splitting into continuation PES packets.
pub const MAX_PES_PAYLOAD_BYTES: usize = 65_500;
const DEFAULT_VIDEO_STREAM_ID: u8 = stream_id::VIDEO_MIN;
const DEFAULT_AUDIO_STREAM_ID: u8 = stream_id::AUDIO_MIN;
const DEFAULT_MUX_RATE: u32 = 25_000;

/// Stateful MPEG-2 PS muxer supporting H.264/HEVC video and AAC/G.711A/G.711U audio.
pub struct MpegPsMuxer {
    video_stream_type: Option<u8>,
    audio_stream_type: Option<u8>,
    h264_param_sets: Vec<Vec<u8>>,
    hevc_param_sets: Vec<Vec<u8>>,
    adts: Option<AdtsConfig>,
    psm_version: u8,
    config_dirty: bool,
    base_ticks: u64,
}

impl Default for MpegPsMuxer {
    fn default() -> Self {
        Self::new()
    }
}

impl MpegPsMuxer {
    pub fn new() -> Self {
        Self {
            video_stream_type: None,
            audio_stream_type: None,
            h264_param_sets: Vec::new(),
            hevc_param_sets: Vec::new(),
            adts: None,
            psm_version: 0,
            config_dirty: false,
            base_ticks: 0,
        }
    }

    pub fn with_base_ticks(mut self, base_ticks: u64) -> Self {
        self.base_ticks = base_ticks;
        self
    }

    /// Accept a [`MediaFrame`] and emit zero bytes (for cached configs) or one complete PS Pack.
    pub fn mux_frame(&mut self, frame: &MediaFrame) -> MpegPsAdapterResult<Bytes> {
        match frame {
            MediaFrame::VideoConfig { config, .. } => {
                self.cache_video_config(config)?;
                Ok(Bytes::new())
            }
            MediaFrame::AudioConfig { config, .. } => {
                self.cache_audio_config(config)?;
                Ok(Bytes::new())
            }
            MediaFrame::Video {
                frame_info,
                payload,
            } => {
                let is_key = matches!(frame_info.frame_type, FrameType::KeyFrame);
                let mut annexb = Vec::new();
                let stype = match payload {
                    VideoFrameUnit::H264 { nal_units } => {
                        if is_key {
                            for ps in &self.h264_param_sets {
                                annexb.extend_from_slice(&[0, 0, 0, 1]);
                                annexb.extend_from_slice(ps);
                            }
                        }
                        for nalu in nal_units {
                            annexb.extend_from_slice(&[0, 0, 0, 1]);
                            let raw = nalu.encode_to_bytes()?;
                            annexb.extend_from_slice(&raw);
                        }
                        stream_type::H264
                    }
                    VideoFrameUnit::Hevc { nal_units } => {
                        if is_key {
                            for ps in &self.hevc_param_sets {
                                annexb.extend_from_slice(&[0, 0, 0, 1]);
                                annexb.extend_from_slice(ps);
                            }
                        }
                        for nalu in nal_units {
                            annexb.extend_from_slice(&[0, 0, 0, 1]);
                            let raw = nalu.encode_to_bytes()?;
                            annexb.extend_from_slice(&raw);
                        }
                        stream_type::HEVC
                    }
                    _ => return Err(MpegPsAdapterError::UnsupportedCodec),
                };
                if self.video_stream_type != Some(stype) {
                    self.video_stream_type = Some(stype);
                    self.config_dirty = true;
                }
                let pts = ns_to_ps_ticks(frame_info.timestamp.pts(), self.base_ticks);
                let dts = ns_to_ps_ticks(frame_info.timestamp.dts(), self.base_ticks);
                self.encode_pack(
                    dts.get(),
                    is_key || self.config_dirty,
                    DEFAULT_VIDEO_STREAM_ID,
                    Some(pts),
                    (pts != dts).then_some(dts),
                    &annexb,
                )
            }
            MediaFrame::Audio {
                frame_info,
                payload,
            } => {
                let mut framed = BytesMut::new();
                let (stype, data) = match frame_info.codec_id {
                    AudioCodecCommon::AAC => {
                        let config = self
                            .adts
                            .as_ref()
                            .ok_or(MpegPsAdapterError::MissingConfig { codec: "AAC" })?;
                        config.encode_access_unit(payload, &mut ByteWriter::new(&mut framed))?;
                        (stream_type::AAC_ADTS, framed.as_ref())
                    }
                    AudioCodecCommon::G711ALawLogarithmicPCM => {
                        (stream_type::G711A, payload.as_ref())
                    }
                    AudioCodecCommon::G711MULawLogarithmicPCM => {
                        (stream_type::G711U, payload.as_ref())
                    }
                    _ => return Err(MpegPsAdapterError::UnsupportedCodec),
                };
                if self.audio_stream_type != Some(stype) {
                    self.audio_stream_type = Some(stype);
                    self.config_dirty = true;
                }
                let pts = ns_to_ps_ticks(frame_info.timestamp_nano, self.base_ticks);
                self.encode_pack(
                    pts.get(),
                    self.config_dirty,
                    DEFAULT_AUDIO_STREAM_ID,
                    Some(pts),
                    None,
                    data,
                )
            }
            MediaFrame::Metadata { .. } => Ok(Bytes::new()),
        }
    }

    fn cache_video_config(&mut self, config: &VideoConfig) -> MpegPsAdapterResult<()> {
        match config {
            VideoConfig::H264(cfg) => {
                self.h264_param_sets.clear();
                if let Some(avcc) = &cfg.avc_decoder_configuration_record {
                    for sps in &avcc.sequence_parameter_sets {
                        self.h264_param_sets
                            .push(sps.parameter_set.try_to_nalu()?.encode_to_vec()?);
                    }
                    for pps in &avcc.picture_parameter_sets {
                        self.h264_param_sets
                            .push(pps.parameter_set.try_to_nalu()?.encode_to_vec()?);
                    }
                } else {
                    if let Some(sps) = &cfg.sps {
                        self.h264_param_sets
                            .push(sps.try_to_nalu()?.encode_to_vec()?);
                    }
                    if let Some(pps) = &cfg.pps {
                        self.h264_param_sets
                            .push(pps.try_to_nalu()?.encode_to_vec()?);
                    }
                }
                if self.video_stream_type != Some(stream_type::H264) {
                    self.video_stream_type = Some(stream_type::H264);
                    self.config_dirty = true;
                }
            }
            VideoConfig::Hevc(cfg) => {
                self.hevc_param_sets.clear();
                if let Some(hvcc) = &cfg.hvcc {
                    for arr in &hvcc.arrays {
                        for nalu in &arr.nalus {
                            self.hevc_param_sets.push(nalu.to_vec());
                        }
                    }
                } else {
                    if let Some(vps) = &cfg.vps {
                        self.hevc_param_sets.push(vps.to_nalu().encode_to_vec()?);
                    }
                    if let Some(sps) = &cfg.sps {
                        self.hevc_param_sets.push(sps.to_nalu().encode_to_vec()?);
                    }
                    if let Some(pps) = &cfg.pps {
                        self.hevc_param_sets.push(pps.to_nalu().encode_to_vec()?);
                    }
                }
                if self.video_stream_type != Some(stream_type::HEVC) {
                    self.video_stream_type = Some(stream_type::HEVC);
                    self.config_dirty = true;
                }
            }
            _ => return Err(MpegPsAdapterError::UnsupportedCodec),
        }
        Ok(())
    }

    fn cache_audio_config(&mut self, config: &AudioConfig) -> MpegPsAdapterResult<()> {
        match config {
            AudioConfig::AAC(asc) => {
                self.adts = Some(AdtsConfig::try_from(asc.as_ref())?);
                if self.audio_stream_type != Some(stream_type::AAC_ADTS) {
                    self.audio_stream_type = Some(stream_type::AAC_ADTS);
                    self.config_dirty = true;
                }
            }
            AudioConfig::G711(cfg) => {
                self.adts = None;
                let stype = match cfg.law() {
                    G711Law::ALaw => stream_type::G711A,
                    G711Law::MuLaw => stream_type::G711U,
                };
                if self.audio_stream_type != Some(stype) {
                    self.audio_stream_type = Some(stype);
                    self.config_dirty = true;
                }
            }
            _ => return Err(MpegPsAdapterError::UnsupportedCodec),
        }
        Ok(())
    }

    fn encode_pack(
        &mut self,
        scr_base: u64,
        include_tables: bool,
        elem_stream_id: u8,
        pts: Option<mpegps_formats::Timestamp33>,
        dts: Option<mpegps_formats::Timestamp33>,
        payload: &[u8],
    ) -> MpegPsAdapterResult<Bytes> {
        let mut out = Vec::with_capacity(64 + payload.len());
        let pack = PsPackHeader::try_new(ScrClock::try_new(scr_base, 0)?, DEFAULT_MUX_RATE, 0)?;
        out.extend_from_slice(&pack.encode_to_vec()?);

        if include_tables {
            let mut bounds = Vec::new();
            let mut streams = Vec::new();
            if let Some(vt) = self.video_stream_type {
                bounds.push(PsStreamBound {
                    stream_id: DEFAULT_VIDEO_STREAM_ID,
                    buffer_bound_scale: true,
                    buffer_size_bound: 232,
                });
                streams.push((vt, DEFAULT_VIDEO_STREAM_ID));
            }
            if let Some(at) = self.audio_stream_type {
                bounds.push(PsStreamBound {
                    stream_id: DEFAULT_AUDIO_STREAM_ID,
                    buffer_bound_scale: false,
                    buffer_size_bound: 32,
                });
                streams.push((at, DEFAULT_AUDIO_STREAM_ID));
            }
            let sys = PsSystemHeader {
                header_length: (6 + bounds.len() * 3) as u16,
                rate_bound: DEFAULT_MUX_RATE,
                audio_bound: u8::from(self.audio_stream_type.is_some()),
                fixed_flag: false,
                csps_flag: false,
                system_audio_lock_flag: true,
                system_video_lock_flag: true,
                video_bound: u8::from(self.video_stream_type.is_some()),
                packet_rate_restriction_flag: false,
                stream_bounds: bounds,
            };
            out.extend_from_slice(&sys.encode_to_vec()?);
            if !streams.is_empty() {
                let psm = ProgramStreamMap::with_streams(self.psm_version, streams)?;
                out.extend_from_slice(&psm.encode_to_vec()?);
                self.psm_version = (self.psm_version + 1) & 0x1F;
            }
            self.config_dirty = false;
        }

        let mut offset = 0usize;
        let mut first = true;
        while offset < payload.len() || first {
            let end = (offset + MAX_PES_PAYLOAD_BYTES).min(payload.len());
            let chunk = &payload[offset..end];
            let (p, d) = if first { (pts, dts) } else { (None, None) };
            let pes = PsPesPacket {
                stream_id: elem_stream_id,
                header_flags: Default::default(),
                extra_header_bytes: Bytes::new(),
                pts: p,
                dts: d,
                payload: Bytes::copy_from_slice(chunk),
            };
            out.extend_from_slice(&pes.encode_to_vec()?);
            offset = end;
            first = false;
            if offset >= payload.len() {
                break;
            }
        }
        Ok(Bytes::from(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codec_aac::mpeg4_configuration::audio_specific_config::{
        AudioSpecificConfig, sampling_frequency_index::SamplingFrequency,
    };
    use codec_common::audio::{
        AudioFrameInfo, ChannelLayout, G711Config, SampleFormat, SampleRate,
    };

    #[test]
    fn adts_round_trip_preserves_nonzero_program_alignment() {
        let asc = AudioSpecificConfig::parse(&[0x19, 0x80, 8, 0xc4, 0, 0, 0, 0]).unwrap();
        let config = AudioConfig::AAC(Box::new(asc));
        let mut mux = MpegPsMuxer::new();
        mux.mux_frame(&MediaFrame::audio_config(0, config.clone()).unwrap())
            .unwrap();
        // SSR mono PCE with six alignment bits set, followed by a silent SCE.
        let raw = Bytes::from_static(&[0xa1, 0x18, 0x80, 0, 0, 0x3f, 0, 0x01, 0x68, 0x20, 0x07]);
        let packet = mux
            .mux_frame(&MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::AAC,
                    FrameType::KeyFrame,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Mono,
                    0,
                ),
                payload: raw.clone(),
            })
            .unwrap();
        let mut frames = Vec::new();
        let mut demux = crate::MpegPsDemuxer::new();
        demux.push(&packet, &mut frames).unwrap();
        frames.extend(demux.flush_eof().unwrap());
        assert!(matches!(frames.as_slice(), [
            MediaFrame::AudioConfig {config: actual, ..}, MediaFrame::Audio {payload, ..}
        ] if actual.same_decoder_config(&config) && payload == &raw));
    }

    #[test]
    fn adts_boundaries_and_config_changes_do_not_silently_rewrite_audio() {
        let mut muxer = MpegPsMuxer::new();
        let mut asc = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap();
        asc.sampling_frequency = SamplingFrequency::explicit(48_000).unwrap();
        muxer
            .cache_audio_config(&AudioConfig::AAC(Box::new(asc.clone())))
            .unwrap();
        let audio = |len| MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::KeyFrame,
                SampleRate::Hz48000,
                SampleFormat::F32,
                ChannelLayout::Stereo,
                0,
            ),
            payload: Bytes::from(vec![0x55; len]),
        };
        assert!(matches!(
            muxer.mux_frame(&audio(8185)),
            Err(MpegPsAdapterError::Aac(_))
        ));
        for raw in [[0x09, 0x94], [0x11, 0x94], [0x21, 0x94]] {
            let short = AudioSpecificConfig::parse(&raw).unwrap();
            let frame = MediaFrame::audio_config(0, AudioConfig::AAC(Box::new(short))).unwrap();
            assert!(matches!(
                muxer.mux_frame(&frame),
                Err(MpegPsAdapterError::Aac(_))
            ));
        }
        asc.sampling_frequency = SamplingFrequency::explicit(47_999).unwrap();
        assert!(matches!(
            muxer.cache_audio_config(&AudioConfig::AAC(Box::new(asc))),
            Err(MpegPsAdapterError::Aac(_))
        ));
        // A rejected config must leave the previous, representable ASC in force.
        let packet = muxer.mux_frame(&audio(8184)).unwrap();
        assert!(
            packet
                .windows(7)
                .any(|h| h == [0xff, 0xf1, 0x4c, 0x83, 0xff, 0xff, 0xfc])
        );
        muxer
            .cache_audio_config(&AudioConfig::G711(G711Config::pcma()))
            .unwrap();
        assert!(matches!(
            muxer.mux_frame(&audio(4)),
            Err(MpegPsAdapterError::MissingConfig { .. })
        ));
    }
}
