use analyzer_core::{
    AnalysisSession, CodecKind, FrameId, FrameKind, SubUnitKind, TrackId, TrackKind,
};
use openh264::{decoder::Decoder, formats::YUVSource};

use crate::{
    diagnostic::DiagnosticSoftwareDecoder,
    errors::DecodeResult,
    frame::{DecodedAudioChunk, DecodedVideoFrame},
    traits::{AudioDecoder, DecodeState, VideoDecoder},
};

/// Real H.264 software decoder backed by OpenH264, with incremental GOP cursor state and clean
/// fallback to [`DiagnosticSoftwareDecoder`] for non-H.264 codecs or synthetic non-VCL stubs.
pub struct HybridVideoDecoder {
    decoder: Option<Decoder>,
    cursor: Option<DecodeCursor>,
    fallback: DiagnosticSoftwareDecoder,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DecodeCursor {
    session_bytes_ptr: usize,
    frame_count: usize,
    track_id: TrackId,
    gop_index: u32,
    last_frame_id: FrameId,
}

impl Default for HybridVideoDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl HybridVideoDecoder {
    pub fn new() -> Self {
        Self {
            decoder: Decoder::new().ok(),
            cursor: None,
            fallback: DiagnosticSoftwareDecoder::new(),
        }
    }

    fn decode_h264_real(
        &mut self,
        session: &AnalysisSession,
        target_frame_id: FrameId,
    ) -> Option<DecodedVideoFrame> {
        let target_frame = session.frame(target_frame_id)?;
        let track_id = target_frame.track_id;
        let session_ptr = session.source.as_slice().as_ptr() as usize;
        let frame_count = session.frames.len();

        let key_idx = find_preceding_keyframe_idx(session, target_frame_id, track_id)?;
        let target_idx = target_frame_id.0 as usize;

        // Check whether we can step forward incrementally inside the already-initialized GOP.
        let incremental_start = match self.cursor {
            Some(c)
                if self.decoder.is_some()
                    && c.session_bytes_ptr == session_ptr
                    && c.frame_count == frame_count
                    && c.track_id == track_id
                    && c.gop_index == target_frame.gop_index
                    && c.last_frame_id.0 < target_frame_id.0 =>
            {
                Some((c.last_frame_id.0 as usize) + 1)
            }
            _ => None,
        };

        let start_idx = match incremental_start {
            Some(idx) => idx,
            None => {
                // Fresh GOP decode from SPS/PPS + preceding IDR.
                let mut dec = Decoder::new().ok()?;
                let config_annexb = extract_h264_annexb_config(session, track_id);
                if !config_annexb.is_empty() {
                    let _ = dec.decode(&config_annexb);
                }
                self.decoder = Some(dec);
                key_idx
            }
        };

        let dec = self.decoder.as_mut()?;
        let mut last_yuv: Option<DecodedVideoFrame> = None;
        let mut fua_buf = Vec::new();

        for idx in start_idx..=target_idx {
            let f = &session.frames[idx];
            if f.track_id != track_id || f.kind == FrameKind::Config {
                continue;
            }
            let annexb_au = extract_h264_frame_annexb(session, f.id, &mut fua_buf);
            if annexb_au.is_empty() {
                continue;
            }
            if let Ok(Some(yuv)) = dec.decode(&annexb_au) {
                last_yuv = Some(copy_yuv_source(
                    &yuv,
                    f.pts_ms,
                    format!("{} (OpenH264)", f.summary),
                ));
            }
        }

        if let Some(frame) = last_yuv {
            self.cursor = Some(DecodeCursor {
                session_bytes_ptr: session_ptr,
                frame_count,
                track_id,
                gop_index: target_frame.gop_index,
                last_frame_id: target_frame_id,
            });
            Some(frame)
        } else {
            self.cursor = None;
            None
        }
    }
}

impl VideoDecoder for HybridVideoDecoder {
    fn decode_frame(&mut self, session: &AnalysisSession, frame_id: FrameId) -> DecodeState {
        let Some(frame) = session.frame(frame_id) else {
            return DecodeState::Undecodable {
                missing_prereq: format!("Frame #{} does not exist in session", frame_id.0),
                nearest_keyframe: None,
            };
        };

        let track = session.track(frame.track_id);
        let is_video_track = track.map(|t| t.kind == TrackKind::Video).unwrap_or(false);
        if !is_video_track {
            return DecodeState::Undecodable {
                missing_prereq: format!(
                    "{} frame #{} is not a video frame",
                    frame.kind.short_badge(),
                    frame.index
                ),
                nearest_keyframe: session.nearest_keyframe_before(frame_id),
            };
        }

        let missing_anchor = session
            .issues_for_frame(frame_id)
            .iter()
            .any(|i| i.code == "MISSING_DECODER_CONFIG");
        if missing_anchor {
            return DecodeState::Undecodable {
                missing_prereq: "Missing antecedent Decoder Config / Keyframe (IDR)".to_owned(),
                nearest_keyframe: session.nearest_keyframe_before(frame_id),
            };
        }

        if frame.codec == CodecKind::H264
            && frame.kind != FrameKind::Config
            && let Some(real_frame) = self.decode_h264_real(session, frame_id)
        {
            if frame.is_corrupted || frame.is_error_propagated {
                let reason = if frame.is_corrupted {
                    format!(
                        "Corrupted frame #{} decoded best-effort (OpenH264): {}",
                        frame.index, frame.summary
                    )
                } else {
                    format!(
                        "Error-propagated P-frame #{} in GOP #{} (OpenH264)",
                        frame.index, frame.gop_index
                    )
                };
                return DecodeState::CorruptedBestEffort {
                    frame: real_frame,
                    reason,
                };
            }
            return DecodeState::Ready(real_frame);
        }

        self.fallback.decode_frame(session, frame_id)
    }
}

impl AudioDecoder for HybridVideoDecoder {
    fn decode_audio(
        &mut self,
        session: &AnalysisSession,
        frame_id: FrameId,
    ) -> DecodeResult<DecodedAudioChunk> {
        self.fallback.decode_audio(session, frame_id)
    }
}

fn find_preceding_keyframe_idx(
    session: &AnalysisSession,
    target_id: FrameId,
    track_id: TrackId,
) -> Option<usize> {
    let target_idx = (target_id.0 as usize).min(session.frames.len().saturating_sub(1));
    session.frames[..=target_idx]
        .iter()
        .rposition(|f| f.track_id == track_id && f.kind == FrameKind::VideoKey && !f.is_corrupted)
}

fn extract_h264_annexb_config(session: &AnalysisSession, track_id: TrackId) -> Vec<u8> {
    let mut out = Vec::new();
    if let Some(avcc) = session
        .track(track_id)
        .and_then(|t| t.decoder_config.as_ref())
        && avcc.len() >= 7
    {
        let num_sps = (avcc[5] & 0x1f) as usize;
        let mut pos = 6usize;
        for _ in 0..num_sps {
            if pos + 2 > avcc.len() {
                break;
            }
            let len = u16::from_be_bytes([avcc[pos], avcc[pos + 1]]) as usize;
            pos += 2;
            if pos + len > avcc.len() {
                break;
            }
            out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            out.extend_from_slice(&avcc[pos..pos + len]);
            pos += len;
        }
        if pos < avcc.len() {
            let num_pps = avcc[pos] as usize;
            pos += 1;
            for _ in 0..num_pps {
                if pos + 2 > avcc.len() {
                    break;
                }
                let len = u16::from_be_bytes([avcc[pos], avcc[pos + 1]]) as usize;
                pos += 2;
                if pos + len > avcc.len() {
                    break;
                }
                out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                out.extend_from_slice(&avcc[pos..pos + len]);
                pos += len;
            }
        }
        if !out.is_empty() {
            return out;
        }
    }

    for frame in &session.frames {
        if frame.track_id != track_id || frame.kind != FrameKind::Config {
            continue;
        }
        for sub in session.sub_units_of(frame.id) {
            if matches!(sub.kind, SubUnitKind::H264Nalu { .. })
                && let Ok(bytes) = session.source.slice(sub.byte_range.clone())
            {
                out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                out.extend_from_slice(bytes);
            }
        }
    }
    out
}

fn extract_h264_frame_annexb(
    session: &AnalysisSession,
    frame_id: FrameId,
    fua_scratch: &mut Vec<u8>,
) -> Vec<u8> {
    let mut out = Vec::new();
    let subs = session.sub_units_of(frame_id);
    fua_scratch.clear();

    for sub in subs {
        match sub.kind {
            SubUnitKind::H264Nalu { .. } => {
                if let Ok(nalu) = session.source.slice(sub.byte_range.clone()) {
                    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                    out.extend_from_slice(nalu);
                }
            }
            SubUnitKind::RtpPacket { .. } => {
                if let Ok(rtp_bytes) = session.source.slice(sub.byte_range.clone())
                    && rtp_bytes.len() > 12
                {
                    let csrc_len = ((rtp_bytes[0] & 0x0f) as usize) * 4;
                    let hdr_len = 12 + csrc_len;
                    if hdr_len < rtp_bytes.len() {
                        append_rtp_h264_payload(&rtp_bytes[hdr_len..], &mut out, fua_scratch);
                    }
                }
            }
            _ => {}
        }
    }
    if !fua_scratch.is_empty() {
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(fua_scratch);
        fua_scratch.clear();
    }
    out
}

fn append_rtp_h264_payload(payload: &[u8], annexb_out: &mut Vec<u8>, fua_scratch: &mut Vec<u8>) {
    if payload.is_empty() {
        return;
    }
    let nal_type = payload[0] & 0x1f;
    match nal_type {
        1..=23 => {
            annexb_out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            annexb_out.extend_from_slice(payload);
        }
        24 => {
            // STAP-A
            let mut pos = 1usize;
            while pos + 2 <= payload.len() {
                let len = u16::from_be_bytes([payload[pos], payload[pos + 1]]) as usize;
                pos += 2;
                if len == 0 || pos + len > payload.len() {
                    break;
                }
                annexb_out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                annexb_out.extend_from_slice(&payload[pos..pos + len]);
                pos += len;
            }
        }
        28 if payload.len() >= 2 => {
            // FU-A
            let fu_ind = payload[0];
            let fu_hdr = payload[1];
            let start = (fu_hdr & 0x80) != 0;
            let end = (fu_hdr & 0x40) != 0;
            if start {
                fua_scratch.clear();
                let reconstructed_nal = (fu_ind & 0xe0) | (fu_hdr & 0x1f);
                fua_scratch.push(reconstructed_nal);
            }
            fua_scratch.extend_from_slice(&payload[2..]);
            if end && !fua_scratch.is_empty() {
                annexb_out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                annexb_out.extend_from_slice(fua_scratch);
                fua_scratch.clear();
            }
        }
        _ => {}
    }
}

fn copy_yuv_source<S: YUVSource>(src: &S, pts_ms: i64, label: String) -> DecodedVideoFrame {
    let (w, h) = src.dimensions();
    let (y_stride, u_stride, v_stride) = src.strides();
    let uv_w = w.div_ceil(2);
    let uv_h = h.div_ceil(2);

    let y_src = src.y();
    let u_src = src.u();
    let v_src = src.v();

    let mut y_plane = Vec::with_capacity(w * h);
    for row in 0..h {
        let start = row * y_stride;
        y_plane.extend_from_slice(&y_src[start..start + w]);
    }

    let mut u_plane = Vec::with_capacity(uv_w * uv_h);
    let mut v_plane = Vec::with_capacity(uv_w * uv_h);
    for row in 0..uv_h {
        let u_start = row * u_stride;
        let v_start = row * v_stride;
        u_plane.extend_from_slice(&u_src[u_start..u_start + uv_w]);
        v_plane.extend_from_slice(&v_src[v_start..v_start + uv_w]);
    }

    DecodedVideoFrame {
        width: w as u32,
        height: h as u32,
        y_plane,
        u_plane,
        v_plane,
        pts_ms,
        label,
    }
}
