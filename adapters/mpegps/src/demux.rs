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
        VideoFrameUnit,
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
use mpegps_formats::{PsRecord, START_CODE_PREFIX, Timestamp33, stream_id, stream_type};
use wire_codec::WireDecode;

use crate::{
    clock::PsClockUnwrapper,
    errors::{MpegPsAdapterError, MpegPsAdapterResult},
};

/// Maximum buffered PS byte stream retained during reassembly (4 MiB).
pub const MAX_DEMUX_BUFFER_BYTES: usize = 4 * 1024 * 1024;
/// Maximum discarded bytes while resynchronizing to the next `00 00 01 xx` start code (64 KiB).
pub const MAX_RESYNC_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VideoStreamKind {
    H264,
    Hevc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioStreamKind {
    AacAdts,
    G711A,
    G711U,
}

#[derive(Default)]
struct PendingVideoAu {
    pts: Option<Timestamp33>,
    dts: Option<Timestamp33>,
    pts_ns: u64,
    dts_ns: u64,
    has_timing: bool,
    kind: Option<VideoStreamKind>,
    data: Vec<u8>,
}

/// Stateful streaming MPEG-2 Program Stream demuxer emitting [`MediaFrame`]s.
pub struct MpegPsDemuxer {
    buf: BytesMut,
    clock: PsClockUnwrapper,
    stream_types: HashMap<u8, u8>,
    pending_video: PendingVideoAu,
    last_h264_sps: Option<Vec<u8>>,
    last_h264_pps: Option<Vec<u8>>,
    last_hevc_vps: Option<Vec<u8>>,
    last_hevc_sps: Option<Vec<u8>>,
    last_hevc_pps: Option<Vec<u8>>,
    emitted_h264_cfg: Option<(Vec<u8>, Vec<u8>)>,
    emitted_hevc_cfg: Option<(Vec<u8>, Vec<u8>, Vec<u8>)>,
    emitted_audio_cfg: Option<AudioStreamKind>,
    emitted_aac_asc: Option<Vec<u8>>,
    last_audio_ts_ns: u64,
    resynced_bytes: usize,
}

impl Default for MpegPsDemuxer {
    fn default() -> Self {
        Self::new()
    }
}

impl MpegPsDemuxer {
    pub fn new() -> Self {
        Self {
            buf: BytesMut::new(),
            clock: PsClockUnwrapper::new(),
            stream_types: HashMap::new(),
            pending_video: PendingVideoAu::default(),
            last_h264_sps: None,
            last_h264_pps: None,
            last_hevc_vps: None,
            last_hevc_sps: None,
            last_hevc_pps: None,
            emitted_h264_cfg: None,
            emitted_hevc_cfg: None,
            emitted_audio_cfg: None,
            emitted_aac_asc: None,
            last_audio_ts_ns: 0,
            resynced_bytes: 0,
        }
    }

    /// Discard any partial in-flight byte buffer and video access unit (e.g. after RTP loss).
    pub fn reset_partial(&mut self) {
        self.buf.clear();
        self.pending_video = PendingVideoAu::default();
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
            let Some(rec_len) = record_wire_len(&self.buf) else {
                break;
            };
            let record = {
                let raw_record = Bytes::copy_from_slice(&self.buf[..rec_len]);
                let mut reader = wire_codec::ByteReader::from_bytes(raw_record);
                match PsRecord::decode(&mut reader) {
                    Ok(rec) => {
                        let consumed = rec_len - reader.remaining();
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
            self.handle_record(record, &mut out)?;
        }
        Ok(out)
    }

    /// Flush the currently buffered video access unit at an explicit access-unit boundary
    /// (such as RTP marker bit `M=1` or timestamp transition).
    pub fn finish_access_unit(&mut self) -> MpegPsAdapterResult<Vec<MediaFrame>> {
        let mut out = Vec::new();
        self.flush_pending_video(&mut out)?;
        Ok(out)
    }

    /// Flush any remaining buffered video access unit at stream EOF.
    pub fn flush_eof(&mut self) -> MpegPsAdapterResult<Vec<MediaFrame>> {
        self.finish_access_unit()
    }

    fn handle_record(
        &mut self,
        record: PsRecord,
        out: &mut Vec<MediaFrame>,
    ) -> MpegPsAdapterResult<()> {
        match record {
            PsRecord::PackHeader(_) => {
                self.flush_pending_video(out)?;
            }
            PsRecord::SystemHeader(_) => {}
            PsRecord::ProgramStreamMap(psm) => {
                for entry in psm.elementary_streams {
                    self.stream_types
                        .insert(entry.elementary_stream_id, entry.stream_type);
                }
            }
            PsRecord::ProgramEnd => {
                self.flush_pending_video(out)?;
            }
            PsRecord::Pes(pes) => {
                let sid = pes.stream_id;
                if (stream_id::VIDEO_MIN..=stream_id::VIDEO_MAX).contains(&sid) {
                    let kind = self.resolve_video_kind(sid, &pes.payload);
                    let timing_changed = self.pending_video.has_timing
                        && ((pes.pts.is_some() && pes.pts != self.pending_video.pts)
                            || (pes.dts.is_some() && pes.dts != self.pending_video.dts));
                    if timing_changed && !self.pending_video.data.is_empty() {
                        self.flush_pending_video(out)?;
                    }
                    if !self.pending_video.has_timing && (pes.pts.is_some() || pes.dts.is_some()) {
                        let (pts_ns, dts_ns) = self.clock.unwrap_pair_ns(pes.pts, pes.dts)?;
                        self.pending_video.pts = pes.pts;
                        self.pending_video.dts = pes.dts;
                        self.pending_video.pts_ns = pts_ns;
                        self.pending_video.dts_ns = dts_ns;
                        self.pending_video.has_timing = true;
                    }
                    if self.pending_video.kind.is_none() {
                        self.pending_video.kind = kind;
                    }
                    if self
                        .pending_video
                        .data
                        .len()
                        .saturating_add(pes.payload.len())
                        > MAX_DEMUX_BUFFER_BYTES
                    {
                        self.pending_video = PendingVideoAu::default();
                        return Err(MpegPsAdapterError::BufferLimitExceeded {
                            len: pes.payload.len(),
                            limit: MAX_DEMUX_BUFFER_BYTES,
                        });
                    }
                    self.pending_video.data.extend_from_slice(&pes.payload);
                } else if (stream_id::AUDIO_MIN..=stream_id::AUDIO_MAX).contains(&sid) {
                    self.handle_audio_pes(sid, pes.pts, pes.dts, &pes.payload, out)?;
                }
            }
        }
        Ok(())
    }

    fn resolve_video_kind(&self, sid: u8, payload: &[u8]) -> Option<VideoStreamKind> {
        match self.stream_types.get(&sid).copied() {
            Some(stream_type::H264) => Some(VideoStreamKind::H264),
            Some(stream_type::HEVC) => Some(VideoStreamKind::Hevc),
            Some(_) => None,
            None => {
                // Default fallback when PSM has not arrived yet: infer H.264 if Annex-B start code present.
                find_start_code(payload).map(|_| VideoStreamKind::H264)
            }
        }
    }

    fn handle_audio_pes(
        &mut self,
        sid: u8,
        pts: Option<Timestamp33>,
        dts: Option<Timestamp33>,
        payload: &[u8],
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
        let base_ts_ns = if pts.is_some() || dts.is_some() {
            let (pts_ns, _) = self.clock.unwrap_pair_ns(pts, dts)?;
            self.last_audio_ts_ns = pts_ns;
            pts_ns
        } else {
            self.last_audio_ts_ns
        };
        match kind {
            AudioStreamKind::AacAdts => self.emit_aac_adts(payload, base_ts_ns, out)?,
            AudioStreamKind::G711A | AudioStreamKind::G711U => {
                let codec_id = if kind == AudioStreamKind::G711A {
                    AudioCodecCommon::G711ALawLogarithmicPCM
                } else {
                    AudioCodecCommon::G711MULawLogarithmicPCM
                };
                if self.emitted_audio_cfg != Some(kind) {
                    let g711_cfg = if kind == AudioStreamKind::G711A {
                        G711Config::pcma()
                    } else {
                        G711Config::pcmu()
                    };
                    let cfg = AudioConfig::G711(g711_cfg);
                    out.push(MediaFrame::audio_config(base_ts_ns, cfg)?);
                    self.emitted_audio_cfg = Some(kind);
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
                    payload: Bytes::copy_from_slice(payload),
                });
            }
        }
        Ok(())
    }

    fn emit_aac_adts(
        &mut self,
        payload: &[u8],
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
                if self.emitted_aac_asc.as_deref() != Some(bytes.as_slice()) {
                    out.push(MediaFrame::audio_config(base_ts_ns, audio_cfg)?);
                    self.emitted_aac_asc = Some(bytes.clone());
                    self.emitted_audio_cfg = Some(AudioStreamKind::AacAdts);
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
                payload: Bytes::copy_from_slice(raw),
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

    fn flush_pending_video(&mut self, out: &mut Vec<MediaFrame>) -> MpegPsAdapterResult<()> {
        let pending = std::mem::take(&mut self.pending_video);
        if pending.data.is_empty() {
            return Ok(());
        }
        let kind = pending.kind.unwrap_or(VideoStreamKind::H264);
        match kind {
            VideoStreamKind::H264 => self.emit_h264_au(&pending, out),
            VideoStreamKind::Hevc => self.emit_hevc_au(&pending, out),
        }
    }

    fn emit_h264_au(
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
            if raw.is_empty() {
                continue;
            }
            let Ok(nalu) = NalUnit::decode_exact(Bytes::copy_from_slice(raw)) else {
                continue;
            };
            match nalu.header.nal_unit_type {
                NALUType::SPS => {
                    if self.last_h264_sps.as_deref() != Some(raw) {
                        self.last_h264_sps = Some(raw.to_vec());
                        cfg_updated = true;
                    }
                }
                NALUType::PPS => {
                    if self.last_h264_pps.as_deref() != Some(raw) {
                        self.last_h264_pps = Some(raw.to_vec());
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
        if let (Some(sps_raw), Some(pps_raw)) = (&self.last_h264_sps, &self.last_h264_pps)
            && (cfg_updated
                || self.emitted_h264_cfg.as_ref() != Some(&(sps_raw.clone(), pps_raw.clone())))
        {
            let sps_nalu = NalUnit::decode_exact(Bytes::copy_from_slice(sps_raw))?;
            let pps_nalu = NalUnit::decode_exact(Bytes::copy_from_slice(pps_raw))?;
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
            self.emitted_h264_cfg = Some((sps_raw.clone(), pps_raw.clone()));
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

    fn emit_hevc_au(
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
            if raw.len() < 2 {
                continue;
            }
            let Ok(hdr) = HevcNaluHeader::from_bytes([raw[0], raw[1]]) else {
                continue;
            };
            let nalu = HevcNalUnit::new(hdr, Bytes::copy_from_slice(&raw[2..]));
            match hdr.nal_unit_type {
                HevcNaluType::VpsNut => {
                    if self.last_hevc_vps.as_deref() != Some(raw) {
                        self.last_hevc_vps = Some(raw.to_vec());
                        cfg_updated = true;
                    }
                }
                HevcNaluType::SpsNut => {
                    if self.last_hevc_sps.as_deref() != Some(raw) {
                        self.last_hevc_sps = Some(raw.to_vec());
                        cfg_updated = true;
                    }
                }
                HevcNaluType::PpsNut => {
                    if self.last_hevc_pps.as_deref() != Some(raw) {
                        self.last_hevc_pps = Some(raw.to_vec());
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
        if let (Some(vps_raw), Some(sps_raw), Some(pps_raw)) = (
            &self.last_hevc_vps,
            &self.last_hevc_sps,
            &self.last_hevc_pps,
        ) && (cfg_updated
            || self.emitted_hevc_cfg.as_ref()
                != Some(&(vps_raw.clone(), sps_raw.clone(), pps_raw.clone())))
        {
            let vps_b = Bytes::copy_from_slice(vps_raw);
            let sps_b = Bytes::copy_from_slice(sps_raw);
            let pps_b = Bytes::copy_from_slice(pps_raw);
            let vps_n = HevcNalUnit::new(
                HevcNaluHeader::from_bytes([vps_b[0], vps_b[1]])?,
                vps_b.slice(2..),
            );
            let sps_n = HevcNalUnit::new(
                HevcNaluHeader::from_bytes([sps_b[0], sps_b[1]])?,
                sps_b.slice(2..),
            );
            let pps_n = HevcNalUnit::new(
                HevcNaluHeader::from_bytes([pps_b[0], pps_b[1]])?,
                pps_b.slice(2..),
            );
            let vps = HevcVps::from_nalu(&vps_n)?;
            let sps = HevcSps::from_nalu(&sps_n)?;
            let pps = HevcPps::from_nalu(&pps_n)?;
            let hvcc = HevcDecoderConfigurationRecord::try_from_parameter_sets(
                vec![vps_b],
                vec![sps_b],
                vec![pps_b],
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
            self.emitted_hevc_cfg = Some((vps_raw.clone(), sps_raw.clone(), pps_raw.clone()));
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

fn record_wire_len(buf: &[u8]) -> Option<usize> {
    if buf.len() < 4 {
        return None;
    }
    match buf[3] {
        stream_id::PROGRAM_END => Some(4),
        stream_id::PACK_HEADER => {
            if buf.len() < 14 {
                return None;
            }
            let len = 14 + usize::from(buf[13] & 0x07);
            (buf.len() >= len).then_some(len)
        }
        id if id >= stream_id::SYSTEM_HEADER => {
            if buf.len() < 6 {
                return None;
            }
            let len = 6 + usize::from(u16::from_be_bytes([buf[4], buf[5]]));
            (buf.len() >= len).then_some(len)
        }
        _ => Some(4),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let mut demux = MpegPsDemuxer::new();
        let mut out = Vec::new();
        let err = demux
            .emit_aac_adts(
                &[0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07],
                0,
                &mut out,
            )
            .unwrap_err();
        assert!(matches!(err, MpegPsAdapterError::CorruptAdts { .. }));
    }

    #[test]
    fn g711_demux_emits_s16_sample_format() {
        let mut demux = MpegPsDemuxer::new();
        demux.stream_types.insert(0xC0, stream_type::G711A);
        let mut out = Vec::new();
        demux
            .handle_audio_pes(
                0xC0,
                Some(Timestamp33::new_masked(0)),
                None,
                &[0xD5; 160],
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

    #[test]
    fn many_small_pes_records_demux_without_quadratic_buffer_cloning() {
        let mut stream = Vec::with_capacity(64 * 1024);
        // Append 2,000 tiny padding/private PES packets (20 bytes each = 40 KiB) followed by
        // one trailing partial packet to keep `self.buf` non-empty.
        for _ in 0..2_000 {
            stream.extend_from_slice(&[0x00, 0x00, 0x01, 0xBE, 0x00, 0x0E]);
            stream.extend_from_slice(&[0xFF; 14]);
        }
        stream.extend_from_slice(&[0x00, 0x00, 0x01, 0xE0, 0xFF, 0xFF, 0x00, 0x00]);
        let mut demux = MpegPsDemuxer::new();
        assert!(demux.push(&stream).unwrap().is_empty());
        assert_eq!(demux.buf.len(), 8);
    }
}
