//! MPEG-2 Transport Stream muxer converting `MediaFrame`s to 188-byte TS packets.

mod vvc;
use vvc::TemporalMux;

use std::sync::Arc;

use bytes::{Bytes, BytesMut};
use codec_aac::{
    adts::AdtsHeader, mpeg4_configuration::audio_specific_config::AudioSpecificConfig,
};
use codec_common::{
    FrameType,
    audio::{AudioCodecCommon, AudioConfig, OpusConfig},
    video::{VideoCodecCommon, VideoConfig, VideoFrameUnit},
};
use codec_h264::nalu::NalUnit;
use codec_h264::nalu_type::NALUType;
use codec_hevc::nalu::{HevcNalUnit, HevcNaluType};
use codec_mp3::{Mp3Header, MpegVersion};
use codec_opus::head::OpusChannelMapping;
use codec_vvc::{VvcAccessUnit, VvcAccessUnitAssembler, VvcConfig, VvcNaluType, VvcSuffixHistory};
use media_core::MediaFrame;
use mpegts_formats::{
    AdaptationField, OpusAudioHeader, PCR_BASE_MASK_33, PCR_EXTENSION_MOD, PatProgram, PatSection,
    Pcr, PesHeader, Pid, PmtSection, PmtStream, TS_PACKET_LEN, TsDescriptor, TsPacket,
    psi::VvcTemporalPlan, stream_id, stream_type,
};
use wire_codec::{ByteReader, ByteWriter, NaluPackaging, WireDecode, WireEncode, WireEncodeWith};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    clock::ns_to_pcr,
    errors::{MpegTsAdapterError, MpegTsAdapterResult},
    ns_to_ticks_mod33,
};

/// Codecs with a transport stream mapping in this muxer. Individual
/// configurations and access units still undergo validation on write.
pub fn supports_video_codec(codec: VideoCodecCommon) -> bool {
    matches!(
        codec,
        VideoCodecCommon::AVC | VideoCodecCommon::HEVC | VideoCodecCommon::VVC
    )
}

pub fn supports_audio_codec(codec: AudioCodecCommon) -> bool {
    matches!(
        codec,
        AudioCodecCommon::AAC
            | AudioCodecCommon::MP3
            | AudioCodecCommon::AC3
            | AudioCodecCommon::OPUS
    )
}

pub const DEFAULT_PMT_PID: u16 = 0x1000;
pub const DEFAULT_VIDEO_PID: u16 = 0x0100;
pub const DEFAULT_AUDIO_PID: u16 = 0x0101;
const ANNEXB_START_CODE: &[u8] = &[0x00, 0x00, 0x00, 0x01];
const H264_AUD_NALU: &[u8] = &[0x09, 0xF0];
const HEVC_AUD_NALU: &[u8] = &[0x46, 0x01, 0x50];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MpegTsMuxConfig {
    pub transport_stream_id: u16,
    pub program_number: u16,
    pub pmt_pid: Pid,
    pub video_pid: Pid,
    pub audio_pid: Pid,
    pub pat_pmt_interval_ns: u64,
    pub pcr_interval_ns: u64,
    /// Starting 90 kHz 33-bit timestamp base (useful for testing wraparound across `2^33`).
    pub base_timestamp_ticks: u64,
}

impl Default for MpegTsMuxConfig {
    fn default() -> Self {
        Self {
            transport_stream_id: 1,
            program_number: 1,
            pmt_pid: Pid::new(DEFAULT_PMT_PID).expect("valid PID"),
            video_pid: Pid::new(DEFAULT_VIDEO_PID).expect("valid PID"),
            audio_pid: Pid::new(DEFAULT_AUDIO_PID).expect("valid PID"),
            pat_pmt_interval_ns: 500_000_000,
            pcr_interval_ns: 40_000_000,
            base_timestamp_ticks: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VvcRefresh {
    Required,
    AtNextTemporalZero,
    Current,
}

#[derive(Debug, Clone)]
enum VideoTrackState {
    H264 {
        sps: Vec<Bytes>,
        pps: Vec<Bytes>,
        force_ps: bool,
    },
    Hevc {
        vps: Vec<Bytes>,
        sps: Vec<Bytes>,
        pps: Vec<Bytes>,
        force_ps: bool,
    },
    Vvc {
        /// Announced base sets and, after a successful write, the active
        /// prefix sets already delivered on this output.
        config: VvcConfig,
        /// Active suffix APS actually carried on this output. A source
        /// snapshot alone can also contain sets from before the join.
        sent_suffix_aps: VvcSuffixHistory,
        refresh: VvcRefresh,
    },
}

impl VideoTrackState {
    fn stream_type(&self) -> u8 {
        match self {
            Self::H264 { .. } => stream_type::AVC,
            Self::Hevc { .. } => stream_type::HEVC,
            Self::Vvc { .. } => stream_type::VVC,
        }
    }
}

#[derive(Debug, Clone)]
enum AudioTrackState {
    Aac(Box<AudioSpecificConfig>),
    Mp3 { version: MpegVersion },
    Ac3,
    Opus(OpusConfig),
}

impl AudioTrackState {
    fn pmt_stream(&self, pid: Pid) -> PmtStream {
        match self {
            Self::Aac(_) => PmtStream {
                stream_type: stream_type::AAC_ADTS,
                elementary_pid: pid,
                descriptors: Vec::new(),
            },
            Self::Mp3 { version } => PmtStream {
                stream_type: if *version == MpegVersion::Mpeg1 {
                    stream_type::MPEG1_AUDIO
                } else {
                    stream_type::MPEG2_AUDIO
                },
                elementary_pid: pid,
                descriptors: Vec::new(),
            },
            Self::Ac3 => PmtStream {
                stream_type: stream_type::AC3_ATSC,
                elementary_pid: pid,
                descriptors: vec![TsDescriptor::registration(*b"AC-3")],
            },
            Self::Opus(cfg) => PmtStream {
                stream_type: stream_type::PES_PRIVATE_DATA,
                elementary_pid: pid,
                descriptors: vec![
                    TsDescriptor::registration(*b"Opus"),
                    TsDescriptor::opus_extension(opus_channel_config_code(cfg)),
                ],
            },
        }
    }

    fn pes_stream_id(&self) -> u8 {
        match self {
            Self::Aac(_) | Self::Mp3 { .. } => stream_id::AUDIO_MIN,
            Self::Ac3 | Self::Opus(_) => stream_id::PRIVATE_STREAM_1,
        }
    }
}

fn opus_channel_config_code(cfg: &OpusConfig) -> u8 {
    match &cfg.channel_mapping {
        None | Some(OpusChannelMapping::Family0) => cfg.channels.count().min(2),
        Some(OpusChannelMapping::Family1Vorbis { .. }) => cfg.channels.count().clamp(1, 8),
        _ => 0x81,
    }
}

/// Incremental Sans-I/O MPEG-2 Transport Stream muxer.
#[derive(Debug)]
pub struct MpegTsMuxer {
    config: MpegTsMuxConfig,
    pat_cc: u8,
    pmt_cc: u8,
    video_cc: u8,
    audio_cc: u8,
    pmt_version: u8,
    psi_dirty: bool,
    last_psi_ns: Option<u64>,
    last_pcr_ns: Option<u64>,
    video: Option<VideoTrackState>,
    vvc_temporal: Option<TemporalMux>,
    vvc_clock: vvc::VvcClock,
    audio: Option<AudioTrackState>,
    emitted_opus_trim: bool,
}

/// Checked output parameters shared by a listener's sessions. Each session
/// starts with its own PSI, continuity counters and VVC sequence state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MpegTsMuxPlan {
    config: MpegTsMuxConfig,
    temporal: Option<Arc<VvcTemporalPlan>>,
}

impl Default for MpegTsMuxPlan {
    fn default() -> Self {
        Self::try_new(MpegTsMuxConfig::default(), None).expect("valid default MPEG-TS plan")
    }
}

impl MpegTsMuxPlan {
    /// A temporal plan restricts the video track to single-layer VVC.
    /// Without one, VVC uses a single video PID and no temporal subsets.
    pub fn try_new(
        config: MpegTsMuxConfig,
        temporal: Option<VvcTemporalPlan>,
    ) -> MpegTsAdapterResult<Self> {
        if config.program_number == 0 {
            return Err(MpegTsAdapterError::InvalidConfig(
                "program_number must be non-zero (0 is reserved for NIT)",
            ));
        }
        if !config.pmt_pid.is_assignable()
            || !config.video_pid.is_assignable()
            || !config.audio_pid.is_assignable()
            || config.pmt_pid == config.video_pid
            || config.pmt_pid == config.audio_pid
            || config.video_pid == config.audio_pid
        {
            return Err(MpegTsAdapterError::InvalidConfig(
                "PMT, video, and audio PIDs must be distinct non-reserved PIDs (0x0010..=0x1FFE)",
            ));
        }
        if let Some(plan) = &temporal {
            if vvc::clock_interval(config.pcr_interval_ns) == 0 {
                return Err(MpegTsAdapterError::InvalidConfig(
                    "VVC PCR interval is shorter than one 27 MHz tick",
                ));
            }
            if plan.base_pid() != config.video_pid {
                return Err(MpegTsAdapterError::InvalidConfig(
                    "VVC temporal base PID must match video_pid",
                ));
            }
            if plan
                .ranges()
                .iter()
                .any(|(pid, _)| *pid == config.pmt_pid || *pid == config.audio_pid)
            {
                return Err(MpegTsAdapterError::InvalidConfig(
                    "VVC temporal PIDs must not overlap PMT or audio PIDs",
                ));
            }
        }
        Ok(Self {
            config,
            temporal: temporal.map(Arc::new),
        })
    }

    pub fn config(&self) -> MpegTsMuxConfig {
        self.config
    }

    pub fn vvc_temporal_plan(&self) -> Option<&VvcTemporalPlan> {
        self.temporal.as_deref()
    }

    pub fn muxer(&self) -> MpegTsMuxer {
        MpegTsMuxer {
            config: self.config,
            pat_cc: 0,
            pmt_cc: 0,
            video_cc: 0,
            audio_cc: 0,
            pmt_version: 0,
            psi_dirty: true,
            last_psi_ns: None,
            last_pcr_ns: None,
            video: None,
            vvc_temporal: self.temporal.clone().map(TemporalMux::new),
            vvc_clock: vvc::VvcClock::new(self.config.pcr_interval_ns),
            audio: None,
            emitted_opus_trim: false,
        }
    }
}

/// Why live playback cannot continue with the selected video.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoRejection {
    /// The codec has no TS mapping, or the VVC transport rejected the video.
    Transport,
    /// A fixed VVC temporal layout requires every selected AU to be representable.
    TemporalPlan,
}

impl MpegTsMuxer {
    pub fn new(config: MpegTsMuxConfig) -> MpegTsAdapterResult<Self> {
        Ok(MpegTsMuxPlan::try_new(config, None)?.muxer())
    }

    /// Route whole single-layer VVC access units to the selected temporal PIDs.
    /// The base PID carries the program clock. VVC input is checked against
    /// the SPS transport rate and CPB size using the H.222.0 leak method.
    /// This does not validate the decoded picture buffer or Annex C timing.
    pub fn new_with_vvc_temporal_plan(
        config: MpegTsMuxConfig,
        plan: VvcTemporalPlan,
    ) -> MpegTsAdapterResult<Self> {
        Ok(MpegTsMuxPlan::try_new(config, Some(plan))?.muxer())
    }

    pub fn config(&self) -> MpegTsMuxConfig {
        self.config
    }

    /// A temporal selection fixes the video codec, including after track changes.
    pub fn requires_vvc(&self) -> bool {
        self.vvc_temporal.is_some()
    }

    /// Reject an incompatible video assignment before starting playback.
    /// AV2 has no TS mapping and must not silently fall back to audio.
    /// Parameter sets and actual samples are checked separately on input.
    pub fn check_video_assignment(&self, codec: VideoCodecCommon) -> MpegTsAdapterResult<()> {
        if codec == VideoCodecCommon::AV2 || (self.requires_vvc() && codec != VideoCodecCommon::VVC)
        {
            return Err(MpegTsAdapterError::UnsupportedVideoCodec(codec));
        }
        Ok(())
    }

    /// Skipping a rejected VVC picture could send later pictures without their reference.
    /// An expired audio PES can also fail the VVC clock check, but does not
    /// invalidate the video. Classify only the frame that failed to commit.
    pub fn video_rejection(
        &self,
        frame: &MediaFrame,
        error: &MpegTsAdapterError,
    ) -> Option<VideoRejection> {
        if !frame.is_video() {
            return None;
        }
        if error.is_unmapped_av2() || matches!(error, MpegTsAdapterError::UnsupportedVvc { .. }) {
            return Some(VideoRejection::Transport);
        }
        self.requires_vvc().then_some(VideoRejection::TemporalPlan)
    }

    /// Force PAT and PMT emission ahead of the next media packet (e.g. start of a new segment).
    pub fn mark_segment_boundary(&mut self) {
        self.last_psi_ns = None;
        self.last_pcr_ns = None;
        if let Some(VideoTrackState::Vvc { refresh, .. }) = &mut self.video {
            *refresh = VvcRefresh::Required;
        }
        if let Some(temporal) = &mut self.vvc_temporal {
            temporal.start_segment();
        }
        self.vvc_clock.start_segment();
    }

    /// Mux one [`MediaFrame`] into zero or more 188-byte TS packets appended to `out`.
    /// Transactional: on error, `out` and all muxer state remain unchanged.
    pub fn push_frame(
        &mut self,
        frame: &MediaFrame,
        out: &mut BytesMut,
    ) -> MpegTsAdapterResult<()> {
        let out_checkpoint = out.len();
        let saved_pat_cc = self.pat_cc;
        let saved_pmt_cc = self.pmt_cc;
        let saved_video_cc = self.video_cc;
        let saved_audio_cc = self.audio_cc;
        let saved_pmt_version = self.pmt_version;
        let saved_psi_dirty = self.psi_dirty;
        let saved_last_psi_ns = self.last_psi_ns;
        let saved_last_pcr_ns = self.last_pcr_ns;
        let saved_video = self.video.clone();
        let saved_temporal = self.vvc_temporal.clone();
        let saved_clock = self.vvc_clock.clone();
        let saved_audio = self.audio.clone();
        let saved_emitted_opus_trim = self.emitted_opus_trim;

        let res = match frame {
            MediaFrame::VideoConfig { config, .. } => self.update_video_config(config),
            MediaFrame::AudioConfig { config, .. } => self.update_audio_config(config),
            MediaFrame::Video {
                frame_info,
                payload,
            } => self.mux_video(
                frame_info.codec_id,
                frame_info.frame_type == FrameType::KeyFrame,
                frame_info.timestamp.dts(),
                frame_info.timestamp.pts(),
                payload,
                out,
            ),
            MediaFrame::Audio {
                frame_info,
                payload,
            } => self.mux_audio(frame_info.codec_id, frame_info.timestamp_nano, payload, out),
            MediaFrame::Metadata { .. } => Ok(()),
        }
        .and_then(|()| {
            // Each descriptor can fit its own ES and still overflow the single
            // PMT section when repeated across the temporal hierarchy.
            if self.vvc_temporal.is_some()
                && self.video.is_some()
                && matches!(
                    frame,
                    MediaFrame::VideoConfig { .. } | MediaFrame::AudioConfig { .. }
                )
            {
                self.program_map(self.config.video_pid)?;
            }
            Ok(())
        });
        if res.is_err() {
            out.truncate(out_checkpoint);
            self.pat_cc = saved_pat_cc;
            self.pmt_cc = saved_pmt_cc;
            self.video_cc = saved_video_cc;
            self.audio_cc = saved_audio_cc;
            self.pmt_version = saved_pmt_version;
            self.psi_dirty = saved_psi_dirty;
            self.last_psi_ns = saved_last_psi_ns;
            self.last_pcr_ns = saved_last_pcr_ns;
            self.video = saved_video;
            self.vvc_temporal = saved_temporal;
            self.vvc_clock = saved_clock;
            self.audio = saved_audio;
            self.emitted_opus_trim = saved_emitted_opus_trim;
        }
        res
    }

    fn update_video_config(&mut self, config: &VideoConfig) -> MpegTsAdapterResult<()> {
        self.check_video_assignment(VideoCodecCommon::from(config))?;
        config.validate_parameter_sets()?;
        match config {
            VideoConfig::H264(cfg) => {
                let mut sps = Vec::new();
                let mut pps = Vec::new();
                if let Some(avcc) = &cfg.avc_decoder_configuration_record {
                    for item in &avcc.sequence_parameter_sets {
                        let nal = item
                            .parameter_set
                            .try_to_nalu()
                            .ctx(MpegTsAdapterError::EncodeVideoAccessUnit, |e| {
                                frame!("mpegts.mux.h264_sps").with_reason(e.diagnostic())
                            })?;
                        sps.push(encode_nal_h264(&nal)?);
                    }
                    for item in &avcc.picture_parameter_sets {
                        let nal = item
                            .parameter_set
                            .try_to_nalu()
                            .ctx(MpegTsAdapterError::EncodeVideoAccessUnit, |e| {
                                frame!("mpegts.mux.h264_pps").with_reason(e.diagnostic())
                            })?;
                        pps.push(encode_nal_h264(&nal)?);
                    }
                } else {
                    if let Some(s) = &cfg.sps {
                        let nal = s
                            .try_to_nalu()
                            .ctx(MpegTsAdapterError::EncodeVideoAccessUnit, |e| {
                                frame!("mpegts.mux.h264_sps").with_reason(e.diagnostic())
                            })?;
                        sps.push(encode_nal_h264(&nal)?);
                    }
                    if let Some(p) = &cfg.pps {
                        let nal = p
                            .try_to_nalu()
                            .ctx(MpegTsAdapterError::EncodeVideoAccessUnit, |e| {
                                frame!("mpegts.mux.h264_pps").with_reason(e.diagnostic())
                            })?;
                        pps.push(encode_nal_h264(&nal)?);
                    }
                }
                let stream_changed = !matches!(self.video, Some(VideoTrackState::H264 { .. }));
                if stream_changed {
                    self.bump_pmt();
                }
                self.video = Some(VideoTrackState::H264 {
                    sps,
                    pps,
                    force_ps: true,
                });
                Ok(())
            }
            VideoConfig::Hevc(cfg) => {
                let mut vps = Vec::new();
                let mut sps = Vec::new();
                let mut pps = Vec::new();
                if let Some(hvcc) = cfg.to_or_get_hvcc()? {
                    for array in &hvcc.arrays {
                        match array.nal_unit_type {
                            HevcNaluType::VpsNut => vps.extend(array.nalus.iter().cloned()),
                            HevcNaluType::SpsNut => sps.extend(array.nalus.iter().cloned()),
                            HevcNaluType::PpsNut => pps.extend(array.nalus.iter().cloned()),
                            _ => {}
                        }
                    }
                }
                let stream_changed = !matches!(self.video, Some(VideoTrackState::Hevc { .. }));
                if stream_changed {
                    self.bump_pmt();
                }
                self.video = Some(VideoTrackState::Hevc {
                    vps,
                    sps,
                    pps,
                    force_ps: true,
                });
                Ok(())
            }
            VideoConfig::Vvc(cfg) => {
                let sent_suffix_aps = match &self.video {
                    Some(VideoTrackState::Vvc { config, .. }) if config.same_base_sets(cfg) => {
                        // The AU binds the effective APS. An announcement alone
                        // neither delivers new prefixes nor refreshes base sets.
                        return Ok(());
                    }
                    Some(VideoTrackState::Vvc {
                        sent_suffix_aps, ..
                    }) => sent_suffix_aps.clone(),
                    _ => {
                        self.bump_pmt();
                        VvcSuffixHistory::default()
                    }
                };
                if let Some(temporal) = &mut self.vvc_temporal
                    && temporal.configure(cfg)?
                {
                    self.bump_pmt();
                }
                self.vvc_clock.configure(
                    cfg,
                    self.config.video_pid,
                    self.vvc_temporal.as_ref(),
                    None,
                )?;
                self.video = Some(VideoTrackState::Vvc {
                    config: cfg.as_ref().clone(),
                    sent_suffix_aps,
                    refresh: VvcRefresh::Required,
                });
                Ok(())
            }
            other => Err(MpegTsAdapterError::UnsupportedVideoCodec(
                VideoCodecCommon::from(other),
            )),
        }
    }

    fn update_audio_config(&mut self, config: &AudioConfig) -> MpegTsAdapterResult<()> {
        match config {
            AudioConfig::AAC(asc) => {
                let stream_changed = !matches!(self.audio, Some(AudioTrackState::Aac(_)));
                if stream_changed {
                    self.bump_pmt();
                }
                self.audio = Some(AudioTrackState::Aac(asc.clone()));
                Ok(())
            }
            AudioConfig::Mp3(mp3) => {
                let next_ver = mp3.version();
                let stream_changed = !matches!(
                    self.audio,
                    Some(AudioTrackState::Mp3 { version }) if version == next_ver
                );
                if stream_changed {
                    self.bump_pmt();
                }
                self.audio = Some(AudioTrackState::Mp3 { version: next_ver });
                Ok(())
            }
            AudioConfig::Ac3(_) => {
                let stream_changed = !matches!(self.audio, Some(AudioTrackState::Ac3));
                if stream_changed {
                    self.bump_pmt();
                }
                self.audio = Some(AudioTrackState::Ac3);
                Ok(())
            }
            AudioConfig::Opus(opus) => {
                let changed = match &self.audio {
                    Some(AudioTrackState::Opus(prev)) => {
                        opus_channel_config_code(prev) != opus_channel_config_code(opus)
                    }
                    _ => true,
                };
                if changed {
                    self.bump_pmt();
                }
                self.audio = Some(AudioTrackState::Opus(opus.clone()));
                Ok(())
            }
            other @ (AudioConfig::Eac3(_) | AudioConfig::G711(_) | AudioConfig::G722(_)) => Err(
                MpegTsAdapterError::UnsupportedAudioCodec(AudioCodecCommon::from(other)),
            ),
        }
    }

    fn bump_pmt(&mut self) {
        if self.psi_dirty {
            return;
        }
        // An audio-only PMT change does not retire a live VVC representation.
        // Repeat its parameter sets at the next legal base-layer AU. A new
        // segment or configuration still needs its own in-band sets first.
        if let Some(VideoTrackState::Vvc { refresh, .. }) = &mut self.video
            && *refresh == VvcRefresh::Current
        {
            *refresh = VvcRefresh::AtNextTemporalZero;
        }
        self.pmt_version = (self.pmt_version + 1) & 0x1F;
        self.psi_dirty = true;
    }

    fn maybe_emit_psi(
        &mut self,
        ts_ns: u64,
        force: bool,
        pcr_pid: Pid,
        out: &mut BytesMut,
    ) -> MpegTsAdapterResult<()> {
        let interval_due = self
            .last_psi_ns
            .is_none_or(|prev| ts_ns.saturating_sub(prev) >= self.config.pat_pmt_interval_ns);
        if !(force || self.psi_dirty || interval_due) {
            return Ok(());
        }
        let pat = PatSection::new(
            self.config.transport_stream_id,
            0,
            vec![PatProgram {
                program_number: self.config.program_number,
                pid: self.config.pmt_pid,
            }],
        )?;
        let pmt = self.program_map(pcr_pid)?;
        emit_psi_section(Pid::PAT, &mut self.pat_cc, &pat, out)?;
        emit_psi_section(self.config.pmt_pid, &mut self.pmt_cc, &pmt, out)?;
        self.psi_dirty = false;
        self.last_psi_ns = Some(ts_ns);
        Ok(())
    }

    fn program_map(&self, pcr_pid: Pid) -> MpegTsAdapterResult<PmtSection> {
        let mut streams = Vec::new();
        if let Some(video) = &self.video {
            if let Some(temporal) = &self.vvc_temporal {
                streams.extend_from_slice(temporal.declarations());
            } else {
                streams.push(PmtStream {
                    stream_type: video.stream_type(),
                    elementary_pid: self.config.video_pid,
                    descriptors: Vec::new(),
                });
            }
        }
        if let Some(audio) = &self.audio {
            streams.push(audio.pmt_stream(self.config.audio_pid));
        }
        Ok(PmtSection::new(
            self.config.program_number,
            self.pmt_version,
            pcr_pid,
            Vec::new(),
            streams,
        )?)
    }

    fn should_emit_pcr(&self, ts_ns: u64, force: bool) -> bool {
        force
            || self
                .last_pcr_ns
                .is_none_or(|prev| ts_ns.saturating_sub(prev) >= self.config.pcr_interval_ns)
    }

    fn pcr_at(&self, ts_ns: u64) -> Pcr {
        let base = if self.vvc_temporal.is_some() {
            self.config.base_timestamp_ticks & PCR_BASE_MASK_33
        } else {
            self.config.base_timestamp_ticks
        };
        ns_to_pcr(ts_ns, base.saturating_mul(PCR_EXTENSION_MOD))
    }

    fn mux_video(
        &mut self,
        codec: VideoCodecCommon,
        is_keyframe: bool,
        dts_ns: u64,
        pts_ns: u64,
        payload: &VideoFrameUnit,
        out: &mut BytesMut,
    ) -> MpegTsAdapterResult<()> {
        // Build the complete Annex-B AU before touching PAT/PMT, CCs, or `out`.
        self.check_video_assignment(codec)?;
        // An audio PMT can already include a pending video declaration.
        // Move PCR_PID only when this video PES can actually take over.
        let from_audio = self.vvc_clock.audio_anchor();
        if from_audio {
            self.bump_pmt();
        }
        let (au, is_keyframe, decode) = match (codec, payload) {
            (VideoCodecCommon::AVC, VideoFrameUnit::H264 { nal_units }) => (
                self.build_h264_au(is_keyframe, nal_units)?,
                is_keyframe,
                None,
            ),
            (VideoCodecCommon::HEVC, VideoFrameUnit::Hevc { nal_units }) => (
                self.build_hevc_au(is_keyframe, nal_units)?,
                is_keyframe,
                None,
            ),
            (VideoCodecCommon::VVC, _) => {
                let (au, key, position) = self.build_vvc_au(payload, dts_ns, pts_ns)?;
                (au, key, Some(position))
            }
            _ => return Err(MpegTsAdapterError::UnsupportedVideoCodec(codec)),
        };

        let base = self.config.base_timestamp_ticks;
        let (index, dts, pts) = if let Some(position) = &decode {
            (position.index, position.dts, position.pts)
        } else {
            (
                0,
                ns_to_ticks_mod33(dts_ns, base),
                ns_to_ticks_mod33(pts_ns, base),
            )
        };
        let dts = (pts_ns != dts_ns).then_some(dts);
        let header = PesHeader::with_timestamps(
            stream_id::VIDEO_MIN + index as u8,
            au.len(),
            Some(pts),
            dts,
            false,
        )?;
        let start = out.len();
        self.maybe_emit_psi(dts_ns, is_keyframe, self.config.video_pid, out)?;
        if let Some(decode) = decode {
            self.vvc_clock.account_other(out.len() - start)?;
            let (pid, cc, base_cc) = if let Some(temporal) = &mut self.vvc_temporal {
                temporal.destination(index)
            } else {
                (self.config.video_pid, &mut self.video_cc, None)
            };
            let clocks = self.vvc_clock.schedule(
                decode,
                &header,
                au.len(),
                is_keyframe,
                base_cc,
                self.audio.is_some(),
            )?;
            // The next non-VVC video uses its own PCR cadence.
            self.last_pcr_ns = None;
            return emit_pes(pid, cc, header, is_keyframe, None, Some(clocks), &au, out);
        }
        let pcr = self
            .should_emit_pcr(dts_ns, is_keyframe || from_audio)
            .then(|| self.pcr_at(dts_ns));
        if let Some(clock) = pcr {
            self.vvc_clock.account_other(out.len() - start)?;
            self.vvc_clock.switch_video(
                dts_ns,
                clock,
                self.config.video_pid,
                self.video_cc,
                out,
            )?;
            self.last_pcr_ns = Some(dts_ns);
        }
        emit_pes(
            self.config.video_pid,
            &mut self.video_cc,
            header,
            is_keyframe,
            pcr,
            None,
            &au,
            out,
        )
    }

    fn build_vvc_au(
        &mut self,
        payload: &VideoFrameUnit,
        dts_ns: u64,
        pts_ns: u64,
    ) -> MpegTsAdapterResult<(BytesMut, bool, vvc::DecodePosition)> {
        let VideoFrameUnit::Vvc { unit } = payload else {
            return Err(MpegTsAdapterError::UnsupportedVideoCodec(
                VideoCodecCommon::VVC,
            ));
        };
        let (index, pid) = if let Some(temporal) = &mut self.vvc_temporal {
            let (index, pid, changed) = temporal.select(unit)?;
            if changed {
                self.bump_pmt();
            }
            (index, pid.get())
        } else {
            (0, self.config.video_pid.get())
        };
        let cfg = unit.config();
        let random_access = unit.can_start_stream();
        let (previous, mut sent_suffix_aps, next_refresh) = match &self.video {
            Some(VideoTrackState::Vvc {
                config,
                sent_suffix_aps,
                refresh,
            }) => {
                if !config.same_base_sets(cfg) {
                    return Err(MpegTsAdapterError::UnsupportedVvc {
                        pid,
                        reason: "access unit does not match the announced VVC configuration",
                    });
                }
                let defer = *refresh == VvcRefresh::AtNextTemporalZero && unit.temporal_id() != 0;
                let reuse = (*refresh == VvcRefresh::Current || defer) && !random_access;
                (
                    reuse.then_some(config),
                    sent_suffix_aps.clone(),
                    if defer { *refresh } else { VvcRefresh::Current },
                )
            }
            _ => (None, VvcSuffixHistory::default(), VvcRefresh::Current),
        };
        if self.vvc_temporal.is_some() && unit.temporal_id() != 0 && previous.is_none() {
            return Err(MpegTsAdapterError::UnsupportedVvc {
                pid,
                reason: "a temporal representation requires a TemporalId 0 configuration first",
            });
        }
        self.vvc_clock.bind_unit(
            unit,
            self.config.video_pid,
            self.vvc_temporal.as_ref(),
            &sent_suffix_aps,
            !matches!(self.video, Some(VideoTrackState::Vvc { .. })),
        )?;
        if !sent_suffix_aps.advance(unit) {
            return Err(MpegTsAdapterError::UnsupportedVvc {
                pid,
                reason: "VVC picture needs a suffix APS from a preceding picture",
            });
        }
        let prepared = prepare_vvc_au(unit, previous, &mut self.vvc_clock.opi, pid)?;
        let next = unit
            .config_after_picture()
            .ctx(MpegTsAdapterError::EncodeVideoAccessUnit, |e| {
                frame!("mpegts.mux.vvc.suffix_aps", pid).with_reason(e.diagnostic())
            })?;
        let payload = prepared.as_ref().unwrap_or(payload);
        let mut out = BytesMut::new();
        payload
            .encode_with(
                &mut ByteWriter::new(&mut out),
                NaluPackaging::AnnexB {
                    four_byte_start_code: false,
                },
            )
            .ctx(MpegTsAdapterError::EncodeVideoAccessUnit, |e| {
                frame!("mpegts.mux.vvc", pid).with_reason(e.diagnostic())
            })?;
        let VideoFrameUnit::Vvc { unit: on_wire } = payload else {
            unreachable!()
        };
        let bound =
            self.vvc_clock
                .bind_output(self.vvc_temporal.as_mut(), index, unit, on_wire, &out)?;
        let position = self.vvc_clock.advance_clock(
            bound.as_ref().unwrap_or(unit),
            index,
            dts_ns,
            pts_ns,
            self.config.base_timestamp_ticks,
        )?;
        if !matches!(self.video, Some(VideoTrackState::Vvc { .. })) {
            self.bump_pmt();
        }
        self.video = Some(VideoTrackState::Vvc {
            config: next,
            sent_suffix_aps,
            refresh: next_refresh,
        });
        Ok((out, random_access, position))
    }

    fn build_h264_au(
        &mut self,
        is_keyframe: bool,
        nal_units: &[NalUnit],
    ) -> MpegTsAdapterResult<BytesMut> {
        let mut encoded_nals = Vec::with_capacity(nal_units.len());
        let mut has_aud = false;
        let mut has_sps = false;
        let mut has_pps = false;
        let mut new_sps = Vec::new();
        let mut new_pps = Vec::new();

        for nal in nal_units {
            let raw = encode_nal_h264(nal)?;
            match nal.header.nal_unit_type {
                NALUType::AccessUnitDelimiter if encoded_nals.is_empty() => has_aud = true,
                NALUType::SPS => {
                    has_sps = true;
                    new_sps.push(raw.clone());
                }
                NALUType::PPS => {
                    has_pps = true;
                    new_pps.push(raw.clone());
                }
                _ => {}
            }
            encoded_nals.push(raw);
        }

        if !matches!(self.video, Some(VideoTrackState::H264 { .. })) {
            self.bump_pmt();
            self.video = Some(VideoTrackState::H264 {
                sps: new_sps.clone(),
                pps: new_pps.clone(),
                force_ps: false,
            });
        } else if let Some(VideoTrackState::H264 { sps, pps, .. }) = &mut self.video {
            if !new_sps.is_empty() {
                *sps = new_sps;
            }
            if !new_pps.is_empty() {
                *pps = new_pps;
            }
        }

        let Some(VideoTrackState::H264 { sps, pps, force_ps }) = &mut self.video else {
            unreachable!()
        };
        let inject_ps = is_keyframe || *force_ps;
        if inject_ps && (!has_sps && sps.is_empty() || !has_pps && pps.is_empty()) {
            return Err(MpegTsAdapterError::MissingCodecConfig("H.264 SPS/PPS"));
        }

        let mut buf = BytesMut::new();
        if !has_aud {
            buf.extend_from_slice(ANNEXB_START_CODE);
            buf.extend_from_slice(H264_AUD_NALU);
        }
        if inject_ps {
            if !has_sps {
                for s in sps.iter() {
                    buf.extend_from_slice(ANNEXB_START_CODE);
                    buf.extend_from_slice(s);
                }
            }
            if !has_pps {
                for p in pps.iter() {
                    buf.extend_from_slice(ANNEXB_START_CODE);
                    buf.extend_from_slice(p);
                }
            }
            *force_ps = false;
        }
        for raw in encoded_nals {
            buf.extend_from_slice(ANNEXB_START_CODE);
            buf.extend_from_slice(&raw);
        }
        Ok(buf)
    }

    fn build_hevc_au(
        &mut self,
        is_keyframe: bool,
        nal_units: &[HevcNalUnit],
    ) -> MpegTsAdapterResult<BytesMut> {
        let mut encoded_nals = Vec::with_capacity(nal_units.len());
        let mut has_aud = false;
        let mut has_vps = false;
        let mut has_sps = false;
        let mut has_pps = false;
        let mut new_vps = Vec::new();
        let mut new_sps = Vec::new();
        let mut new_pps = Vec::new();

        for nal in nal_units {
            let raw = encode_nal_hevc(nal)?;
            match nal.header.nal_unit_type {
                HevcNaluType::AudNut if encoded_nals.is_empty() => has_aud = true,
                HevcNaluType::VpsNut => {
                    has_vps = true;
                    new_vps.push(raw.clone());
                }
                HevcNaluType::SpsNut => {
                    has_sps = true;
                    new_sps.push(raw.clone());
                }
                HevcNaluType::PpsNut => {
                    has_pps = true;
                    new_pps.push(raw.clone());
                }
                _ => {}
            }
            encoded_nals.push(raw);
        }

        if !matches!(self.video, Some(VideoTrackState::Hevc { .. })) {
            self.bump_pmt();
            self.video = Some(VideoTrackState::Hevc {
                vps: new_vps.clone(),
                sps: new_sps.clone(),
                pps: new_pps.clone(),
                force_ps: false,
            });
        } else if let Some(VideoTrackState::Hevc { vps, sps, pps, .. }) = &mut self.video {
            if !new_vps.is_empty() {
                *vps = new_vps;
            }
            if !new_sps.is_empty() {
                *sps = new_sps;
            }
            if !new_pps.is_empty() {
                *pps = new_pps;
            }
        }

        let Some(VideoTrackState::Hevc {
            vps,
            sps,
            pps,
            force_ps,
        }) = &mut self.video
        else {
            unreachable!()
        };
        let inject_ps = is_keyframe || *force_ps;
        if inject_ps
            && (!has_vps && vps.is_empty()
                || !has_sps && sps.is_empty()
                || !has_pps && pps.is_empty())
        {
            return Err(MpegTsAdapterError::MissingCodecConfig("HEVC VPS/SPS/PPS"));
        }

        let mut buf = BytesMut::new();
        if !has_aud {
            buf.extend_from_slice(ANNEXB_START_CODE);
            buf.extend_from_slice(HEVC_AUD_NALU);
        }
        if inject_ps {
            if !has_vps {
                for v in vps.iter() {
                    buf.extend_from_slice(ANNEXB_START_CODE);
                    buf.extend_from_slice(v);
                }
            }
            if !has_sps {
                for s in sps.iter() {
                    buf.extend_from_slice(ANNEXB_START_CODE);
                    buf.extend_from_slice(s);
                }
            }
            if !has_pps {
                for p in pps.iter() {
                    buf.extend_from_slice(ANNEXB_START_CODE);
                    buf.extend_from_slice(p);
                }
            }
            *force_ps = false;
        }
        for raw in encoded_nals {
            buf.extend_from_slice(ANNEXB_START_CODE);
            buf.extend_from_slice(&raw);
        }
        Ok(buf)
    }

    fn mux_audio(
        &mut self,
        codec: AudioCodecCommon,
        ts_ns: u64,
        payload: &Bytes,
        out: &mut BytesMut,
    ) -> MpegTsAdapterResult<()> {
        let mut framed = BytesMut::new();
        let pes_id = match codec {
            AudioCodecCommon::AAC => {
                let Some(AudioTrackState::Aac(asc)) = &self.audio else {
                    return Err(MpegTsAdapterError::MissingCodecConfig(
                        "AAC AudioSpecificConfig",
                    ));
                };
                if AdtsHeader::has_syncword(payload)
                    && AdtsHeader::parse(payload).is_ok_and(|h| h.aac_frame_length == payload.len())
                {
                    framed.extend_from_slice(payload);
                } else {
                    let adts = AdtsHeader::from_asc(asc, payload.len())
                        .ctx(MpegTsAdapterError::EncodeAudioAccessUnit, |e| {
                            frame!("mpegts.mux.adts").with_reason(e.diagnostic())
                        })?;
                    adts.encode(&mut ByteWriter::new(&mut framed))
                        .ctx(MpegTsAdapterError::EncodeAudioAccessUnit, |e| {
                            frame!("mpegts.mux.adts").with_reason(e.diagnostic())
                        })?;
                    framed.extend_from_slice(payload);
                }
                stream_id::AUDIO_MIN
            }
            AudioCodecCommon::MP3 => {
                let hdr = Mp3Header::decode(&mut ByteReader::from_slice(payload))
                    .ctx(MpegTsAdapterError::EncodeAudioAccessUnit, |e| {
                        frame!("mpegts.mux.mp3").with_reason(e.diagnostic())
                    })?;
                let version = hdr.version;
                let changed = !matches!(
                    self.audio,
                    Some(AudioTrackState::Mp3 { version: v }) if v == version
                );
                if changed {
                    self.bump_pmt();
                    self.audio = Some(AudioTrackState::Mp3 { version });
                }
                framed.extend_from_slice(payload);
                stream_id::AUDIO_MIN
            }
            AudioCodecCommon::AC3 => {
                if !matches!(self.audio, Some(AudioTrackState::Ac3)) {
                    self.bump_pmt();
                    self.audio = Some(AudioTrackState::Ac3);
                }
                framed.extend_from_slice(payload);
                stream_id::PRIVATE_STREAM_1
            }
            AudioCodecCommon::OPUS => {
                let pre_skip = match &self.audio {
                    Some(AudioTrackState::Opus(cfg)) => cfg.pre_skip,
                    _ => {
                        self.bump_pmt();
                        let cfg = OpusConfig::default();
                        let pre_skip = cfg.pre_skip;
                        self.audio = Some(AudioTrackState::Opus(cfg));
                        pre_skip
                    }
                };
                let start_trim = if !self.emitted_opus_trim && pre_skip > 0 {
                    self.emitted_opus_trim = true;
                    Some(pre_skip.min(0x1FFF))
                } else {
                    None
                };
                let hdr = OpusAudioHeader {
                    start_trim_flag: start_trim.is_some(),
                    end_trim_flag: false,
                    control_extension_flag: false,
                    au_size: payload.len(),
                    start_trim,
                    end_trim: None,
                    control_extension_data: None,
                };
                hdr.encode(&mut ByteWriter::new(&mut framed))?;
                framed.extend_from_slice(payload);
                stream_id::PRIVATE_STREAM_1
            }
            other => return Err(MpegTsAdapterError::UnsupportedAudioCodec(other)),
        };

        let pes_id = self
            .audio
            .as_ref()
            .map_or(pes_id, AudioTrackState::pes_stream_id);
        let start = out.len();
        let on_audio = self.video.is_none()
            || self.vvc_clock.audio_anchor()
            || (matches!(self.video, Some(VideoTrackState::Vvc { .. }))
                && self.vvc_clock.initial());
        let pcr_pid = if on_audio {
            self.config.audio_pid
        } else {
            self.config.video_pid
        };
        self.maybe_emit_psi(ts_ns, false, pcr_pid, out)?;
        let pts = ns_to_ticks_mod33(ts_ns, self.config.base_timestamp_ticks);
        self.vvc_clock.account_other(out.len() - start)?;
        let cc = self
            .vvc_temporal
            .as_ref()
            .map_or(self.video_cc, vvc::TemporalMux::base_cc);
        let pending = self.vvc_clock.before_audio(ts_ns, pts, cc, out)?;
        let pcr = if on_audio && self.should_emit_pcr(ts_ns, false) {
            self.last_pcr_ns = Some(ts_ns);
            Some(self.vvc_clock.audio_clock(ts_ns, self.pcr_at(ts_ns)))
        } else {
            None
        };
        let pes_start = out.len();
        emit_pes(
            self.config.audio_pid,
            &mut self.audio_cc,
            PesHeader::with_timestamps(pes_id, framed.len(), Some(pts), None, true)?,
            true,
            pcr,
            None,
            &framed,
            out,
        )?;
        if let Some(deadline) = pending {
            self.vvc_clock
                .after_audio(deadline, out.len() - pes_start, cc, out)?;
        } else if on_audio {
            self.vvc_clock.account_other(out.len() - pes_start)?;
        }
        Ok(())
    }
}

// H.222.0 V9 §2.23.1 requires an AUD and the active parameter sets in the ES.
// Keep a verified AU intact on the common path. When inserting NALs, validate
// the resulting order and parameter binding again before writing any TS bytes.
fn prepare_vvc_au(
    unit: &VvcAccessUnit,
    previous: Option<&VvcConfig>,
    opi_history: &mut codec_vvc::access::VvcOpiHistory,
    pid: u16,
) -> MpegTsAdapterResult<Option<VideoFrameUnit>> {
    use VvcNaluType::{AudNut, DciNut, OpiNut, PpsNut, PrefixApsNut, SpsNut, SuffixApsNut, VpsNut};
    let config = unit.config();
    let units = unit.units();
    let inherit = unit.required_suffix_aps().next().is_some();
    let has_aud = units
        .first()
        .is_some_and(|(n, ())| n.header().nal_unit_type == AudNut);
    // On a continuous output only new prefix APS need inserting. Replaying
    // an unchanged SPS here would invalidate a higher-temporal-ID picture.
    let changed = previous != Some(config);
    let missing: Vec<_> = config
        .vps()
        .into_iter()
        .chain([config.sps(), config.pps()])
        .chain(config.aps())
        .filter(|set| {
            changed
                && match set.header().nal_unit_type {
                    SuffixApsNut => false,
                    PrefixApsNut => previous.is_none_or(|prior| !prior.aps().contains(set)),
                    _ => previous.is_none(),
                }
                && !units.iter().any(|(n, ())| n == *set)
        })
        .collect();
    let opi = opi_history
        .advance(unit)
        .map_err(|_| MpegTsAdapterError::UnsupportedVvc {
            pid,
            reason: "cannot signal the selected VVC operating point",
        })?;
    if has_aud && missing.is_empty() && opi.is_none() {
        return Ok(None);
    }
    let mut nals = Vec::with_capacity(
        units.len() + missing.len() + usize::from(!has_aud) + usize::from(opi.is_some()),
    );
    if !has_aud {
        nals.push(
            unit.make_aud()
                .ctx(MpegTsAdapterError::EncodeVideoAccessUnit, |e| {
                    frame!("mpegts.mux.vvc.aud", pid).with_reason(e.diagnostic())
                })?,
        );
    }
    nals.extend(units.iter().map(|(nal, ())| nal.clone()));
    if let Some(opi) = opi {
        if let Some(existing) = nals
            .iter_mut()
            .find(|n| !n.must_discard() && n.header().nal_unit_type == OpiNut)
        {
            *existing = opi;
        } else {
            nals.insert(1, opi); // The AUD is always first in a VVC PES.
        }
    }
    for set in missing {
        let kind = set.header().nal_unit_type;
        let index = nals
            .iter()
            .take_while(|n| match n.header().nal_unit_type {
                AudNut | OpiNut | DciNut | VpsNut => true,
                SpsNut => kind != VpsNut,
                PpsNut => matches!(kind, PpsNut | PrefixApsNut),
                PrefixApsNut => kind == PrefixApsNut,
                _ => false,
            })
            .count();
        nals.insert(index, set.clone());
    }
    let seed = previous
        .cloned()
        .or_else(|| inherit.then(|| config.clone()));
    // Adding an AUD or parameter sets cannot switch the selected OLS.
    let prepared = seed
        .map(VvcAccessUnitAssembler::with_config)
        .unwrap_or_default()
        .with_operating_point(unit.operating_point())
        .assemble(nals)
        .ctx(MpegTsAdapterError::EncodeVideoAccessUnit, |e| {
            frame!("mpegts.mux.vvc.parameter_sets", pid).with_reason(e.diagnostic())
        })?;
    if !prepared.config().same_base_sets(config)
        || config
            .aps()
            .iter()
            .any(|aps| unit.references_aps(aps) && !prepared.config().aps().contains(aps))
    {
        return Err(MpegTsAdapterError::UnsupportedVvc {
            pid,
            reason: "in-band parameter sets select a different VVC configuration",
        });
    }
    Ok(Some(VideoFrameUnit::Vvc {
        unit: Box::new(prepared),
    }))
}

fn encode_nal_h264(nal: &NalUnit) -> MpegTsAdapterResult<Bytes> {
    let mut buf = BytesMut::with_capacity(nal.encoded_len());
    nal.encode(&mut ByteWriter::new(&mut buf))
        .ctx(MpegTsAdapterError::EncodeVideoAccessUnit, |e| {
            frame!("mpegts.mux.h264_nal").with_reason(e.diagnostic())
        })?;
    Ok(buf.freeze())
}

fn encode_nal_hevc(nal: &HevcNalUnit) -> MpegTsAdapterResult<Bytes> {
    let mut buf = BytesMut::with_capacity(nal.encoded_len());
    nal.encode(&mut ByteWriter::new(&mut buf))
        .ctx(MpegTsAdapterError::EncodeVideoAccessUnit, |e| {
            frame!("mpegts.mux.hevc_nal").with_reason(e.diagnostic())
        })?;
    Ok(buf.freeze())
}

fn emit_psi_section<T: WireEncode<Error = mpegts_formats::MpegTsFormatError>>(
    pid: Pid,
    cc: &mut u8,
    section: &T,
    out: &mut BytesMut,
) -> MpegTsAdapterResult<()> {
    let mut sec = BytesMut::with_capacity(1 + section.encoded_size_hint());
    sec.extend_from_slice(&[0x00]); // pointer_field = 0
    section.encode(&mut ByteWriter::new(&mut sec))?;
    let mut offset = 0usize;
    let mut pusi = true;
    while offset < sec.len() {
        let (pkt, taken) = TsPacket::pack_payload(pid, pusi, *cc, None, &sec[offset..])?;
        *cc = (*cc + 1) & 0x0F;
        pusi = false;
        let mut pkt_buf = BytesMut::with_capacity(TS_PACKET_LEN);
        pkt.encode(&mut ByteWriter::new(&mut pkt_buf))?;
        out.extend_from_slice(&pkt_buf);
        offset += taken;
    }
    Ok(())
}

fn first_adaptation(random_access: bool, pcr: Option<Pcr>) -> Option<AdaptationField> {
    (random_access || pcr.is_some()).then(|| AdaptationField {
        random_access_indicator: random_access,
        pcr,
        ..Default::default()
    })
}

#[allow(clippy::too_many_arguments)]
fn emit_pes(
    pid: Pid,
    cc: &mut u8,
    header: PesHeader,
    random_access: bool,
    pcr: Option<Pcr>,
    mut clocks: Option<vvc::ClockBatch>,
    payload: &[u8],
    out: &mut BytesMut,
) -> MpegTsAdapterResult<()> {
    let mut pes = BytesMut::with_capacity(header.encoded_len() + payload.len());
    header.encode(&mut ByteWriter::new(&mut pes))?;
    pes.extend_from_slice(payload);

    let mut offset = 0usize;
    let mut adaptation = first_adaptation(random_access, pcr);
    let mut packets = 0;
    loop {
        if let Some(batch) = &mut clocks
            && let Some(clock) = batch.write_due(packets, *cc, out)?
        {
            adaptation = first_adaptation(packets == 0 && random_access, Some(clock));
        }
        if offset == pes.len() {
            break;
        }
        let (pkt, taken) =
            TsPacket::pack_payload(pid, packets == 0, *cc, adaptation.take(), &pes[offset..])?;
        *cc = (*cc + 1) & 0x0F;
        packets += 1;
        let mut pkt_buf = BytesMut::with_capacity(TS_PACKET_LEN);
        pkt.encode(&mut ByteWriter::new(&mut pkt_buf))?;
        out.extend_from_slice(&pkt_buf);
        offset += taken;
    }
    if clocks.is_some_and(|batch| !batch.complete()) {
        return Err(MpegTsAdapterError::UnsupportedVvc {
            pid: pid.get(),
            reason: "VVC PES packet count disagrees with its clock schedule",
        });
    }
    Ok(())
}
