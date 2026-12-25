//! MPEG-2 Program Stream (`PS`) muxer converting [`MediaFrame`]s into PS Packs.

use bytes::Bytes;
use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_common::{
    FrameType,
    audio::{AudioCodecCommon, AudioConfig, G711Law},
    video::{VideoConfig, VideoFrameUnit},
};
use media_core::MediaFrame;
use mpegps_formats::{
    ProgramStreamMap, PsPackHeader, PsPesPacket, PsStreamBound, PsSystemHeader, PtsDtsFlags,
    ScrClock, stream_id, stream_type,
};
use wire_codec::WireEncode;

use crate::{
    clock::ns_to_ps_ticks,
    errors::{MpegPsAdapterError, MpegPsAdapterResult},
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
    aac_asc: Option<AudioSpecificConfig>,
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
            aac_asc: None,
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
                let (stype, data) = match frame_info.codec_id {
                    AudioCodecCommon::AAC => {
                        let asc = self
                            .aac_asc
                            .as_ref()
                            .ok_or(MpegPsAdapterError::MissingConfig { codec: "AAC" })?;
                        let mut framed = Vec::with_capacity(7 + payload.len());
                        write_adts_header(&mut framed, asc, payload.len());
                        framed.extend_from_slice(payload);
                        (stream_type::AAC_ADTS, framed)
                    }
                    AudioCodecCommon::G711ALawLogarithmicPCM => {
                        (stream_type::G711A, payload.to_vec())
                    }
                    AudioCodecCommon::G711MULawLogarithmicPCM => {
                        (stream_type::G711U, payload.to_vec())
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
                    &data,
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
                self.aac_asc = Some(asc.as_ref().clone());
                if self.audio_stream_type != Some(stream_type::AAC_ADTS) {
                    self.audio_stream_type = Some(stream_type::AAC_ADTS);
                    self.config_dirty = true;
                }
            }
            AudioConfig::G711(cfg) => {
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
        let pack = PsPackHeader {
            scr: ScrClock::new(scr_base, 0),
            program_mux_rate: DEFAULT_MUX_RATE,
            pack_stuffing_length: 0,
        };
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
            let flags = match (p, d) {
                (Some(_), Some(_)) => PtsDtsFlags::PtsAndDts,
                (Some(_), None) => PtsDtsFlags::PtsOnly,
                _ => PtsDtsFlags::None,
            };
            let pes = PsPesPacket {
                stream_id: elem_stream_id,
                pes_packet_length: 0,
                pts_dts_flags: flags,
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

fn write_adts_header(out: &mut Vec<u8>, asc: &AudioSpecificConfig, raw_len: usize) {
    let aot: u8 = asc.audio_object_type.into();
    let profile = aot.saturating_sub(1).min(3);
    let sf_index = u8::from(asc.sampling_frequency_index).min(12);
    let ch_cfg = asc.channel_configuration.min(7);
    let frame_len = (7 + raw_len) as u16;
    out.push(0xFF);
    out.push(0xF1); // MPEG-4, Layer 0, no CRC
    out.push((profile << 6) | (sf_index << 2) | (ch_cfg >> 2));
    out.push(((ch_cfg & 0x03) << 6) | ((frame_len >> 11) as u8 & 0x03));
    out.push(((frame_len >> 3) & 0xFF) as u8);
    out.push((((frame_len & 0x07) as u8) << 5) | 0x1F);
    out.push(0xFC);
}
