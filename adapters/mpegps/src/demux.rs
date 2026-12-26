//! Bounded streaming MPEG-2 Program Stream (`PS`) demuxer.

use std::collections::HashMap;

use bytes::{Bytes, BytesMut};
use codec_aac::{
    adts::AdtsHeader, mpeg4_configuration::audio_specific_config::AudioSpecificConfig,
};
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, G711Config, SampleFormat,
        SampleRate,
    },
    video::{
        H264VideoConfig, HevcVideoConfig, VideoCodecCommon, VideoConfig, VideoFrameInfo,
        VideoFrameUnit, reader::AnnexBCodec,
    },
};
use codec_h26x::annexb::find_annexb_nalu_ranges;
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu::NalUnit,
    nalu_type::NALUType,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use codec_hevc::{
    hvcc::HevcDecoderConfigurationRecord,
    nalu::{HevcNalUnit, HevcNaluHeader, HevcNaluType},
    params::{HevcPps, HevcSps, HevcVps},
};
use media_core::MediaFrame;
use mpegps_formats::{
    PsPesPacket, PsRecord, START_CODE_PREFIX, Timestamp33, stream_id, stream_type,
};
use wire_codec::WireDecode;

use crate::{
    clock::PsClockUnwrapper,
    errors::{MpegPsAdapterError, MpegPsAdapterResult},
};

/// Maximum buffered PS byte stream retained during reassembly (4 MiB).
pub const MAX_DEMUX_BUFFER_BYTES: usize = 4 * 1024 * 1024;
/// Maximum discarded bytes while resynchronizing to the next `00 00 01 xx` start code (64 KiB).
pub const MAX_RESYNC_BYTES: usize = 64 * 1024;

/// Outcome for a completed video access unit, including units that cannot
/// produce media. The analyzer can retain their PES provenance independently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PsVideoAccessUnit {
    pub stream_id: u8,
    pub kind: PsVideoKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PsVideoKind {
    Supported(AnnexBCodec),
    Unsupported { stream_type: u8 },
    Unidentified,
}

impl PsVideoKind {
    /// A current PSM is authoritative even for stream types we cannot decode.
    pub const fn declared(stream_type: u8) -> Self {
        match stream_type {
            stream_type::H264 => Self::Supported(AnnexBCodec::Avc),
            stream_type::HEVC => Self::Supported(AnnexBCodec::Hevc),
            _ => Self::Unsupported { stream_type },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioStreamKind {
    AacAdts,
    G711A,
    G711U,
}

struct PendingVideoAu {
    stream_id: u8,
    pts: Option<Timestamp33>,
    dts: Option<Timestamp33>,
    pts_ns: u64,
    dts_ns: u64,
    data: Vec<u8>,
}

impl PendingVideoAu {
    fn has_timing(&self) -> bool {
        self.pts.is_some() || self.dts.is_some()
    }

    fn ends_before(&self, pes: &PsPesPacket) -> bool {
        self.stream_id != pes.stream_id
            || (self.has_timing()
                && ((pes.pts.is_some() && pes.pts != self.pts)
                    || (pes.dts.is_some() && pes.dts != self.dts)))
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
struct AvcParameters {
    sps: Option<Bytes>,
    pps: Option<Bytes>,
}

#[derive(Clone, Default, PartialEq, Eq)]
struct HevcParameters {
    vps: Option<Bytes>,
    sps: Option<Bytes>,
    pps: Option<Bytes>,
}

enum VideoParameters {
    Avc(AvcParameters),
    Hevc(HevcParameters),
}

impl VideoParameters {
    fn codec(&self) -> AnnexBCodec {
        match self {
            Self::Avc(_) => AnnexBCodec::Avc,
            Self::Hevc(_) => AnnexBCodec::Hevc,
        }
    }
}

/// The record reader and the streaming framer share this single owner of
/// stream declarations, timestamps and partially assembled access units.
#[derive(Default)]
pub struct MpegPsRecordDemuxer {
    clock: PsClockUnwrapper,
    stream_types: HashMap<u8, u8>,
    pending_video: Option<PendingVideoAu>,
    video: HashMap<u8, VideoParameters>,
    audio: HashMap<u8, AudioState>,
}

#[derive(Default)]
struct AudioState {
    config: Option<AudioParameters>,
    last_ts_ns: u64,
}

#[derive(PartialEq, Eq)]
enum AudioParameters {
    Aac(Vec<u8>),
    G711A,
    G711U,
}

/// Stateful streaming MPEG-2 Program Stream demuxer emitting [`MediaFrame`]s.
#[derive(Default)]
pub struct MpegPsDemuxer {
    buf: BytesMut,
    records: MpegPsRecordDemuxer,
    resynced_bytes: usize,
}

impl MpegPsDemuxer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Discard any partial in-flight byte buffer and video access unit (e.g. after RTP loss).
    pub fn reset_partial(&mut self) {
        self.buf.clear();
        self.records.pending_video = None;
        self.resynced_bytes = 0;
    }

    /// Append bytes and decode all complete PS records currently available.
    pub fn push(&mut self, data: &[u8]) -> MpegPsAdapterResult<Vec<MediaFrame>> {
        if self.buf.len().saturating_add(data.len()) > MAX_DEMUX_BUFFER_BYTES {
            return Err(MpegPsAdapterError::BufferLimitExceeded {
                len: self.buf.len().saturating_add(data.len()),
                limit: MAX_DEMUX_BUFFER_BYTES,
            });
        }
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();

        while self.buf.len() >= 4 {
            if !self.buf.starts_with(&START_CODE_PREFIX) {
                let next = find_start_code(&self.buf[1..]).map(|idx| idx + 1);
                let drop_len = next.unwrap_or_else(|| self.buf.len().saturating_sub(2));
                self.resynced_bytes = self.resynced_bytes.saturating_add(drop_len);
                if self.resynced_bytes > MAX_RESYNC_BYTES {
                    self.buf.clear();
                    self.resynced_bytes = 0;
                    return Err(MpegPsAdapterError::ResyncLimitExceeded {
                        limit: MAX_RESYNC_BYTES,
                    });
                }
                let _ = self.buf.split_to(drop_len);
                continue;
            }
            if !can_decode_record(&self.buf) {
                break;
            }
            let record = {
                let frozen = self.buf.clone().freeze();
                let mut reader = wire_codec::ByteReader::from_bytes(frozen);
                match PsRecord::decode(&mut reader) {
                    Ok(rec) => {
                        let consumed = self.buf.len() - reader.remaining();
                        let _ = self.buf.split_to(consumed);
                        self.resynced_bytes = 0;
                        rec
                    }
                    Err(err) => {
                        // Skip the bad start-code prefix so corrupted records do not stall resync.
                        let _ = self.buf.split_to(3);
                        self.resynced_bytes = self.resynced_bytes.saturating_add(3);
                        if self.resynced_bytes > MAX_RESYNC_BYTES {
                            self.buf.clear();
                            self.resynced_bytes = 0;
                            return Err(MpegPsAdapterError::Format(err));
                        }
                        continue;
                    }
                }
            };
            let start = out.len();
            self.records.push_record(&record, &mut out)?;
            // The record API returns slices for exact file provenance. A
            // queued audio frame must not pin the streaming reassembly buffer.
            for frame in &mut out[start..] {
                if let MediaFrame::Audio { payload, .. } = frame {
                    *payload = Bytes::copy_from_slice(payload);
                }
            }
        }
        Ok(out)
    }

    /// Flush the currently buffered video access unit at an explicit access-unit boundary
    /// (such as RTP marker bit `M=1` or timestamp transition).
    pub fn finish_access_unit(&mut self) -> MpegPsAdapterResult<Vec<MediaFrame>> {
        let mut out = Vec::new();
        self.records.finish_access_unit(&mut out)?;
        Ok(out)
    }

    /// Flush any remaining buffered video access unit at stream EOF.
    pub fn flush_eof(&mut self) -> MpegPsAdapterResult<Vec<MediaFrame>> {
        self.finish_access_unit()
    }
}

impl MpegPsRecordDemuxer {
    /// Deliver one already decoded record. Video completed by this boundary
    /// belongs to the preceding PES packets, never to the incoming packet.
    /// Each audio payload is a subslice of the current PES payload.
    pub fn push_record(
        &mut self,
        record: &PsRecord,
        out: &mut Vec<MediaFrame>,
    ) -> MpegPsAdapterResult<Option<PsVideoAccessUnit>> {
        match record {
            PsRecord::PackHeader(_) => self.finish_access_unit(out),
            PsRecord::ProgramStreamMap(psm) if psm.current_next_indicator => {
                let mut next = HashMap::new();
                for entry in &psm.elementary_streams {
                    let sid = entry.elementary_stream_id;
                    if let Some(previous) = next.insert(sid, entry.stream_type)
                        && previous != entry.stream_type
                    {
                        return Err(MpegPsAdapterError::ConflictingStreamType { stream_id: sid });
                    }
                }
                let completed =
                    if self.pending_video.as_ref().is_some_and(|v| {
                        self.stream_types.get(&v.stream_id) != next.get(&v.stream_id)
                    }) {
                        self.finish_access_unit(out)?
                    } else {
                        None
                    };
                self.video
                    .retain(|sid, _| self.stream_types.get(sid) == next.get(sid));
                self.audio
                    .retain(|sid, _| self.stream_types.get(sid) == next.get(sid));
                self.stream_types = next;
                Ok(completed)
            }
            PsRecord::ProgramStreamMap(_) | PsRecord::SystemHeader(_) => Ok(None),
            PsRecord::ProgramEnd => {
                let completed = self.finish_access_unit(out)?;
                *self = Self::default();
                Ok(completed)
            }
            PsRecord::Pes(pes) => {
                let sid = pes.stream_id;
                if (stream_id::VIDEO_MIN..=stream_id::VIDEO_MAX).contains(&sid) {
                    return self.push_video_pes(pes, out);
                }
                if (stream_id::AUDIO_MIN..=stream_id::AUDIO_MAX).contains(&sid) {
                    self.handle_audio_pes(sid, pes.pts, pes.dts, &pes.payload, out)?;
                }
                Ok(None)
            }
        }
    }

    fn push_video_pes(
        &mut self,
        pes: &PsPesPacket,
        out: &mut Vec<MediaFrame>,
    ) -> MpegPsAdapterResult<Option<PsVideoAccessUnit>> {
        let completed = if self
            .pending_video
            .as_ref()
            .is_some_and(|v| v.ends_before(pes))
        {
            self.finish_access_unit(out)?
        } else {
            None
        };
        let pending = self.pending_video.get_or_insert_with(|| PendingVideoAu {
            stream_id: pes.stream_id,
            pts: None,
            dts: None,
            pts_ns: 0,
            dts_ns: 0,
            data: Vec::new(),
        });
        let len = pending.data.len().saturating_add(pes.payload.len());
        if len > MAX_DEMUX_BUFFER_BYTES {
            self.pending_video = None;
            return Err(MpegPsAdapterError::BufferLimitExceeded {
                len,
                limit: MAX_DEMUX_BUFFER_BYTES,
            });
        }
        if !pending.has_timing() && (pes.pts.is_some() || pes.dts.is_some()) {
            (pending.pts_ns, pending.dts_ns) = self.clock.unwrap_pair_ns(pes.pts, pes.dts)?;
            pending.pts = pes.pts;
            pending.dts = pes.dts;
        }
        pending.data.extend_from_slice(&pes.payload);
        Ok(completed)
    }

    fn video_kind(&self, pending: &PendingVideoAu) -> PsVideoKind {
        let sid = pending.stream_id;
        if let Some(&stream_type) = self.stream_types.get(&sid) {
            return PsVideoKind::declared(stream_type);
        }
        let data = &pending.data;
        match (
            AnnexBCodec::Avc.has_sequence_header(data),
            AnnexBCodec::Hevc.has_sequence_header(data),
        ) {
            (true, false) => PsVideoKind::Supported(AnnexBCodec::Avc),
            (false, true) => PsVideoKind::Supported(AnnexBCodec::Hevc),
            (true, true) => PsVideoKind::Unidentified,
            (false, false) => self
                .video
                .get(&sid)
                .map(VideoParameters::codec)
                .filter(|codec| codec.accepts_continuation(data))
                .map_or(PsVideoKind::Unidentified, PsVideoKind::Supported),
        }
    }

    fn handle_audio_pes(
        &mut self,
        sid: u8,
        pts: Option<Timestamp33>,
        dts: Option<Timestamp33>,
        payload: &Bytes,
        out: &mut Vec<MediaFrame>,
    ) -> MpegPsAdapterResult<()> {
        if payload.is_empty() {
            return Ok(());
        }
        let kind = match self.stream_types.get(&sid).copied() {
            Some(stream_type::AAC_ADTS) => AudioStreamKind::AacAdts,
            Some(stream_type::G711A) => AudioStreamKind::G711A,
            Some(stream_type::G711U) => AudioStreamKind::G711U,
            None if AdtsHeader::has_syncword(payload) => AudioStreamKind::AacAdts,
            _ => return Ok(()),
        };
        let audio = self.audio.entry(sid).or_default();
        if pts.is_some() || dts.is_some() {
            (audio.last_ts_ns, _) = self.clock.unwrap_pair_ns(pts, dts)?;
        }
        let base_ts_ns = audio.last_ts_ns;
        match kind {
            AudioStreamKind::AacAdts => audio.emit_aac_adts(payload, base_ts_ns, out)?,
            AudioStreamKind::G711A | AudioStreamKind::G711U => {
                let (codec_id, params, config) = if kind == AudioStreamKind::G711A {
                    (
                        AudioCodecCommon::G711ALawLogarithmicPCM,
                        AudioParameters::G711A,
                        G711Config::pcma(),
                    )
                } else {
                    (
                        AudioCodecCommon::G711MULawLogarithmicPCM,
                        AudioParameters::G711U,
                        G711Config::pcmu(),
                    )
                };
                if audio.config.as_ref() != Some(&params) {
                    out.push(MediaFrame::audio_config(
                        base_ts_ns,
                        AudioConfig::G711(config),
                    )?);
                    audio.config = Some(params);
                }
                let frame_info = AudioFrameInfo::new(
                    codec_id,
                    FrameType::KeyFrame,
                    SampleRate::Hz8000,
                    SampleFormat::S16,
                    ChannelLayout::Mono,
                    base_ts_ns,
                );
                out.push(MediaFrame::Audio {
                    frame_info,
                    payload: payload.clone(),
                });
            }
        }
        Ok(())
    }

    /// Resolve the codec only after reassembly, including at EOF or an RTP marker.
    pub fn finish_access_unit(
        &mut self,
        out: &mut Vec<MediaFrame>,
    ) -> MpegPsAdapterResult<Option<PsVideoAccessUnit>> {
        let Some(pending) = self.pending_video.take() else {
            return Ok(None);
        };
        let stream_id = pending.stream_id;
        let kind = self.video_kind(&pending);
        match kind {
            PsVideoKind::Supported(AnnexBCodec::Avc) => {
                let mut params = match self.video.get(&stream_id) {
                    Some(VideoParameters::Avc(state)) => state.clone(),
                    _ => AvcParameters::default(),
                };
                params.emit(&pending, out)?;
                self.video.insert(stream_id, VideoParameters::Avc(params));
            }
            PsVideoKind::Supported(AnnexBCodec::Hevc) => {
                let mut params = match self.video.get(&stream_id) {
                    Some(VideoParameters::Hevc(state)) => state.clone(),
                    _ => HevcParameters::default(),
                };
                params.emit(&pending, out)?;
                self.video.insert(stream_id, VideoParameters::Hevc(params));
            }
            PsVideoKind::Unsupported { .. } | PsVideoKind::Unidentified => {
                self.video.remove(&stream_id);
            }
        }
        Ok(Some(PsVideoAccessUnit { stream_id, kind }))
    }
}

impl AudioState {
    fn emit_aac_adts(
        &mut self,
        payload: &Bytes,
        base_ts_ns: u64,
        out: &mut Vec<MediaFrame>,
    ) -> MpegPsAdapterResult<()> {
        let mut offset = 0usize;
        let mut frame_index = 0u64;
        while offset + 7 <= payload.len() {
            let slice = &payload[offset..];
            if !AdtsHeader::has_syncword(slice) {
                return Err(MpegPsAdapterError::CorruptAdts {
                    offset,
                    reason: "missing ADTS syncword",
                });
            }
            let hdr = AdtsHeader::parse(slice)?;
            let frame_len = hdr.aac_frame_length;
            let hdr_len = hdr.payload_offset();
            if frame_len < hdr_len || offset + frame_len > payload.len() {
                return Err(MpegPsAdapterError::CorruptAdts {
                    offset,
                    reason: "ADTS frame length out of bounds",
                });
            }
            let raw = &slice[hdr_len..frame_len];
            let asc_bytes = hdr.audio_specific_config_with_pce(raw)?;
            let (sample_rate, channels) = if let Some(ref bytes) = asc_bytes {
                let asc = AudioSpecificConfig::parse(bytes)?;
                let audio_cfg = AudioConfig::AAC(Box::new(asc.clone()));
                let fmt = audio_cfg.audio_format()?;
                if !matches!(&self.config, Some(AudioParameters::Aac(last)) if last == bytes) {
                    out.push(MediaFrame::audio_config(base_ts_ns, audio_cfg)?);
                    self.config = Some(AudioParameters::Aac(bytes.clone()));
                }
                (fmt.sample_rate, fmt.channels)
            } else {
                (SampleRate::Hz48000, ChannelLayout::Mono)
            };
            let ts_ns = base_ts_ns.saturating_add(
                frame_index
                    .saturating_mul(1024)
                    .saturating_mul(1_000_000_000)
                    / u64::from(sample_rate.as_hz().max(1)),
            );
            let frame_info = AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::KeyFrame,
                sample_rate,
                SampleFormat::S16,
                channels,
                ts_ns,
            );
            out.push(MediaFrame::Audio {
                frame_info,
                payload: payload.slice(offset + hdr_len..offset + frame_len),
            });
            offset += frame_len;
            frame_index = frame_index.saturating_add(1);
        }
        if offset != payload.len() {
            return Err(MpegPsAdapterError::CorruptAdts {
                offset,
                reason: "truncated trailing ADTS header",
            });
        }
        Ok(())
    }
}

/// Both avcC and hvcC encode each parameter set length as an unsigned 16-bit
/// number. Bound retained per-stream state even before its companion sets arrive.
fn parameter_bytes(raw: &[u8]) -> MpegPsAdapterResult<Bytes> {
    let limit = usize::from(u16::MAX);
    if raw.len() > limit {
        return Err(MpegPsAdapterError::BufferLimitExceeded {
            len: raw.len(),
            limit,
        });
    }
    Ok(Bytes::copy_from_slice(raw))
}

impl AvcParameters {
    fn emit(
        &mut self,
        pending: &PendingVideoAu,
        out: &mut Vec<MediaFrame>,
    ) -> MpegPsAdapterResult<()> {
        let ranges = find_annexb_nalu_ranges(&pending.data);
        let mut nal_units = Vec::new();
        let mut is_keyframe = false;
        let mut cfg_updated = false;
        for (_, nalu_range) in ranges {
            let raw = &pending.data[nalu_range];
            let nalu = NalUnit::decode_exact(Bytes::copy_from_slice(raw))?;
            match nalu.header.nal_unit_type {
                NALUType::SPS => {
                    if self.sps.as_deref() != Some(raw) {
                        self.sps = Some(parameter_bytes(raw)?);
                        cfg_updated = true;
                    }
                }
                NALUType::PPS => {
                    if self.pps.as_deref() != Some(raw) {
                        self.pps = Some(parameter_bytes(raw)?);
                        cfg_updated = true;
                    }
                }
                NALUType::IDRSlice => {
                    is_keyframe = true;
                    nal_units.push(nalu);
                }
                NALUType::AccessUnitDelimiter => {}
                _ => nal_units.push(nalu),
            }
        }
        if let (Some(sps_raw), Some(pps_raw)) = (&self.sps, &self.pps)
            && cfg_updated
        {
            let sps_nalu = NalUnit::decode_exact(sps_raw.clone())?;
            let pps_nalu = NalUnit::decode_exact(pps_raw.clone())?;
            let sps = Sps::try_from(&sps_nalu)?;
            let chroma = sps
                .profile_idc_related
                .as_ref()
                .map_or(ChromaFormatIdc::Chroma420, |r| r.chroma_format_idc);
            let pps = Pps::try_from((chroma, &pps_nalu))?;
            let avcc = AvcDecoderConfigurationRecord::try_from((&sps, &pps))?;
            out.push(MediaFrame::VideoConfig {
                timestamp_nano: pending.dts_ns,
                config: Box::new(VideoConfig::H264(Box::new(H264VideoConfig {
                    sps: Some(sps),
                    pps: Some(pps),
                    sps_ext: None,
                    avc_decoder_configuration_record: Some(avcc),
                }))),
                layer_id: None,
            });
        }
        if !nal_units.is_empty() {
            let frame_type = if is_keyframe {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            };
            let ts = MediaFrameTimestamp::new(pending.pts_ns, pending.dts_ns);
            out.push(MediaFrame::Video {
                frame_info: VideoFrameInfo::new(VideoCodecCommon::AVC, frame_type, ts),
                payload: VideoFrameUnit::H264 { nal_units },
            });
        }
        Ok(())
    }
}

impl HevcParameters {
    fn emit(
        &mut self,
        pending: &PendingVideoAu,
        out: &mut Vec<MediaFrame>,
    ) -> MpegPsAdapterResult<()> {
        let ranges = find_annexb_nalu_ranges(&pending.data);
        let mut nal_units = Vec::new();
        let mut is_keyframe = false;
        let mut cfg_updated = false;
        for (_, nalu_range) in ranges {
            let raw = &pending.data[nalu_range];
            let hdr = HevcNaluHeader::from_prefix(raw)?;
            let nalu = HevcNalUnit::new(hdr, Bytes::copy_from_slice(&raw[HevcNaluHeader::LEN..]));
            match hdr.nal_unit_type {
                HevcNaluType::VpsNut => {
                    if self.vps.as_deref() != Some(raw) {
                        self.vps = Some(parameter_bytes(raw)?);
                        cfg_updated = true;
                    }
                }
                HevcNaluType::SpsNut => {
                    if self.sps.as_deref() != Some(raw) {
                        self.sps = Some(parameter_bytes(raw)?);
                        cfg_updated = true;
                    }
                }
                HevcNaluType::PpsNut => {
                    if self.pps.as_deref() != Some(raw) {
                        self.pps = Some(parameter_bytes(raw)?);
                        cfg_updated = true;
                    }
                }
                HevcNaluType::IdrWRadl | HevcNaluType::IdrNLp | HevcNaluType::CraNut => {
                    is_keyframe = true;
                    nal_units.push(nalu);
                }
                HevcNaluType::AudNut => {}
                _ => nal_units.push(nalu),
            }
        }
        if let (Some(vps_raw), Some(sps_raw), Some(pps_raw)) = (&self.vps, &self.sps, &self.pps)
            && cfg_updated
        {
            let vps_n = HevcNalUnit::decode_exact(vps_raw.clone())?;
            let sps_n = HevcNalUnit::decode_exact(sps_raw.clone())?;
            let pps_n = HevcNalUnit::decode_exact(pps_raw.clone())?;
            let vps = HevcVps::from_nalu(&vps_n)?;
            let sps = HevcSps::from_nalu(&sps_n)?;
            let pps = HevcPps::from_nalu(&pps_n)?;
            let hvcc = HevcDecoderConfigurationRecord::try_from_parameter_sets(
                vec![vps_raw.clone()],
                vec![sps_raw.clone()],
                vec![pps_raw.clone()],
                &sps,
            )?;
            out.push(MediaFrame::VideoConfig {
                timestamp_nano: pending.dts_ns,
                config: Box::new(VideoConfig::Hevc(Box::new(HevcVideoConfig {
                    vps: Some(vps),
                    sps: Some(sps),
                    pps: Some(pps),
                    hvcc: Some(hvcc),
                }))),
                layer_id: None,
            });
        }
        if !nal_units.is_empty() {
            let frame_type = if is_keyframe {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            };
            let ts = MediaFrameTimestamp::new(pending.pts_ns, pending.dts_ns);
            out.push(MediaFrame::Video {
                frame_info: VideoFrameInfo::new(VideoCodecCommon::HEVC, frame_type, ts),
                payload: VideoFrameUnit::Hevc { nal_units },
            });
        }
        Ok(())
    }
}

fn find_start_code(data: &[u8]) -> Option<usize> {
    data.windows(3).position(|w| w == START_CODE_PREFIX)
}

fn can_decode_record(buf: &[u8]) -> bool {
    if buf.len() < 4 {
        return false;
    }
    match buf[3] {
        stream_id::PROGRAM_END => true,
        stream_id::PACK_HEADER => {
            if buf.len() < 14 {
                return false;
            }
            let stuffing = usize::from(buf[13] & 0x07);
            buf.len() >= 14 + stuffing
        }
        id if id >= stream_id::SYSTEM_HEADER => {
            if buf.len() < 6 {
                return false;
            }
            let len = usize::from(u16::from_be_bytes([buf[4], buf[5]]));
            buf.len() >= 6 + len
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mpegps_formats::{ProgramStreamMap, PtsDtsFlags};
    use wire_codec::WireEncode;

    const VIDEO: u8 = stream_id::VIDEO_MIN;
    const AVC: &[u8] = &[
        0, 0, 1, 9, 0x10, 0, 0, 1, 0x67, 0x42, 0xc0, 0x0a, 0xda, 0x25, 0xb0, 0x11, 0, 0, 3, 0, 1,
        0, 0, 3, 0, 0x3c, 0x0f, 0x12, 0x26, 0xa0, 0, 0, 1, 0x68, 0xce, 0x0f, 0xc8, 0, 0, 1, 0x65,
        0x88, 0x84, 0x3a,
    ];
    const AVC_DELTA: &[u8] = &[0, 0, 1, 0x41, 0x9a, 0x20, 0x26, 0x9c];

    fn pes(stream_id: u8, data: &[u8]) -> Vec<u8> {
        PsPesPacket {
            stream_id,
            pes_packet_length: 0,
            pts_dts_flags: PtsDtsFlags::None,
            pts: None,
            dts: None,
            payload: Bytes::copy_from_slice(data),
        }
        .encode_to_vec()
        .unwrap()
    }

    fn hevc() -> Vec<u8> {
        let dim = std::num::NonZeroU32::new(64).unwrap();
        let mut data = vec![0, 0, 1, 0x46, 1, 0x10];
        for param in [
            HevcVps::default().to_nalu(),
            HevcSps::minimal_main(dim, dim, Default::default()).to_nalu(),
            HevcPps::default().to_nalu(),
        ] {
            data.extend_from_slice(&START_CODE_PREFIX);
            data.extend_from_slice(&param.encode_to_vec().unwrap());
        }
        data.extend_from_slice(&[0, 0, 1, 0x26, 1, 0xac, 0x72]);
        data
    }

    #[test]
    fn mapless_codec_evidence_survives_every_pes_split_and_is_per_stream() {
        let hevc = hevc();
        for (sample, delta, codec) in [
            (AVC, AVC_DELTA, VideoCodecCommon::AVC),
            (
                hevc.as_slice(),
                &[0, 0, 1, 2, 1, 0x61],
                VideoCodecCommon::HEVC,
            ),
        ] {
            for split in 1..sample.len() {
                let mut demux = MpegPsDemuxer::new();
                let wire = [pes(VIDEO, &sample[..split]), pes(VIDEO, &sample[split..])].concat();
                for chunk in wire.chunks(7) {
                    assert!(demux.push(chunk).unwrap().is_empty());
                }
                let frames = demux.finish_access_unit().unwrap();
                assert!(
                    matches!(frames.as_slice(), [MediaFrame::VideoConfig { .. }, MediaFrame::Video { frame_info, .. }] if frame_info.codec_id == codec)
                );
                assert!(demux.push(&pes(VIDEO + 1, delta)).unwrap().is_empty());
                assert!(demux.push(&pes(VIDEO, delta)).unwrap().is_empty());
                let frames = demux.flush_eof().unwrap();
                assert!(
                    matches!(frames.as_slice(), [MediaFrame::Video { frame_info, .. }] if frame_info.codec_id == codec)
                );
                assert!(demux.flush_eof().unwrap().is_empty());
            }
        }
    }

    #[test]
    fn only_current_maps_apply_and_replacement_cannot_resurrect_old_video() {
        let mut demux = MpegPsDemuxer::new();
        let mut psm =
            ProgramStreamMap::with_streams(1, vec![(stream_type::MPEG2_VIDEO, VIDEO)]).unwrap();
        psm.current_next_indicator = false;
        assert!(
            demux
                .push(&psm.encode_to_vec().unwrap())
                .unwrap()
                .is_empty()
        );
        assert!(demux.push(&pes(VIDEO, AVC)).unwrap().is_empty());
        psm.current_next_indicator = true;
        let previous = demux.push(&psm.encode_to_vec().unwrap()).unwrap();
        assert_eq!(previous.len(), 2);
        // Even a valid AVC SPS cannot override an explicit MPEG-2 declaration.
        assert!(demux.push(&pes(VIDEO, AVC)).unwrap().is_empty());
        assert!(demux.finish_access_unit().unwrap().is_empty());
        let empty = ProgramStreamMap::with_streams(2, vec![]).unwrap();
        assert!(
            demux
                .push(&empty.encode_to_vec().unwrap())
                .unwrap()
                .is_empty()
        );
        assert!(demux.push(&pes(VIDEO, AVC_DELTA)).unwrap().is_empty());
        assert!(demux.finish_access_unit().unwrap().is_empty());
        assert!(demux.push(&pes(VIDEO, &hevc())).unwrap().is_empty());
        assert_eq!(demux.finish_access_unit().unwrap().len(), 2);
    }

    #[test]
    fn unknown_start_codes_and_conflicting_headers_do_not_publish_video() {
        for sample in [
            &[0, 0, 1, 0xb3, 0x14, 0, 0xc0, 0x23, 0, 0, 1, 1, 0x12][..],
            &[0, 0, 1, 0x42, 1],
            &[AVC, &hevc()].concat(),
        ] {
            let mut demux = MpegPsDemuxer::new();
            assert!(demux.push(&pes(VIDEO, sample)).unwrap().is_empty());
            assert!(demux.flush_eof().unwrap().is_empty());
        }
    }

    #[test]
    fn conflicting_map_does_not_commit_or_consume_the_pending_au() {
        let mut demux = MpegPsDemuxer::new();
        assert!(demux.push(&pes(VIDEO, AVC)).unwrap().is_empty());
        let map = ProgramStreamMap::with_streams(
            0,
            vec![
                (stream_type::H264, VIDEO),
                (stream_type::MPEG2_VIDEO, VIDEO),
            ],
        )
        .unwrap();
        assert!(matches!(
            demux.push(&map.encode_to_vec().unwrap()),
            Err(MpegPsAdapterError::ConflictingStreamType { stream_id: VIDEO })
        ));
        assert_eq!(demux.finish_access_unit().unwrap().len(), 2);
    }

    #[test]
    fn a_delimiter_only_pes_keeps_the_established_configuration() {
        for (sample, aud, delta) in [
            (AVC, &[0, 0, 1, 9, 0xf0][..], AVC_DELTA),
            (&hevc(), &[0, 0, 1, 0x46, 1, 0x10], &[0, 0, 1, 2, 1, 0x61]),
        ] {
            let mut demux = MpegPsDemuxer::new();
            for (data, count) in [(sample, 2), (aud, 0), (delta, 1)] {
                assert!(demux.push(&pes(VIDEO, data)).unwrap().is_empty());
                assert_eq!(demux.finish_access_unit().unwrap().len(), count);
            }
        }
    }

    #[test]
    fn contradictory_input_invalidates_the_mapless_codec_until_a_new_sps() {
        let mut demux = MpegPsDemuxer::new();
        for (data, count) in [(AVC, 2), (&[0, 0, 1, 0xb3, 1], 0), (AVC_DELTA, 0), (AVC, 2)] {
            assert!(demux.push(&pes(VIDEO, data)).unwrap().is_empty());
            assert_eq!(demux.finish_access_unit().unwrap().len(), count);
        }
    }

    #[test]
    fn malformed_declared_nal_headers_are_not_silently_dropped() {
        for (kind, data) in [
            (stream_type::H264, &[0, 0, 1, 0xe5, 0x80][..]),
            (stream_type::HEVC, &[0, 0, 1, 0x26]),
        ] {
            let mut demux = MpegPsDemuxer::new();
            let psm = ProgramStreamMap::with_streams(1, vec![(kind, VIDEO)]).unwrap();
            demux.push(&psm.encode_to_vec().unwrap()).unwrap();
            demux.push(&pes(VIDEO, data)).unwrap();
            let error = demux.flush_eof().unwrap_err();
            assert!(matches!(
                (kind, error),
                (stream_type::H264, MpegPsAdapterError::H264(_))
                    | (stream_type::HEVC, MpegPsAdapterError::Hevc(_))
            ));
        }
    }

    #[test]
    fn resync_limit_persists_across_multiple_push_calls() {
        let mut demux = MpegPsDemuxer::new();
        let chunk = vec![0xAAu8; 32 * 1024 + 1024];
        assert!(demux.push(&chunk).unwrap().is_empty());
        let err = demux.push(&chunk).unwrap_err();
        assert!(matches!(
            err,
            MpegPsAdapterError::ResyncLimitExceeded { .. }
        ));
    }

    #[test]
    fn corrupt_adts_payload_returns_error() {
        let mut demux = AudioState::default();
        let mut out = Vec::new();
        let err = demux
            .emit_aac_adts(
                &Bytes::from_static(&[0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07]),
                0,
                &mut out,
            )
            .unwrap_err();
        assert!(matches!(err, MpegPsAdapterError::CorruptAdts { .. }));
    }

    #[test]
    fn g711_demux_emits_s16_sample_format() {
        let mut demux = MpegPsRecordDemuxer::default();
        demux.stream_types.insert(0xC0, stream_type::G711A);
        let mut out = Vec::new();
        demux
            .handle_audio_pes(
                0xC0,
                Some(Timestamp33::new_masked(0)),
                None,
                &Bytes::from_static(&[0xD5; 160]),
                &mut out,
            )
            .unwrap();
        let audio = out
            .iter()
            .find_map(|f| match f {
                MediaFrame::Audio { frame_info, .. } => Some(frame_info),
                _ => None,
            })
            .expect("G.711 audio frame");
        assert_eq!(audio.format.sample_format, SampleFormat::S16);
        assert_eq!(audio.format.channels, ChannelLayout::Mono);
    }
}
