use analyzer_core::{AnalysisSession, FrameId, FrameKind, TrackKind};

use crate::{
    errors::{DecodeError, DecodeResult},
    frame::{DecodedAudioChunk, DecodedVideoFrame},
    traits::{AudioDecoder, DecodeState, VideoDecoder},
};

/// Pure-Rust deterministic diagnostic decoder used during Phase 1 before hardware/FFmpeg FFI
/// integration. Generates motion-indexed YUV420p reference patterns and faithfully models all
/// 3 Zone-3 states (`Ready`, `CorruptedBestEffort`, `Undecodable`).
#[derive(Debug, Default)]
pub struct DiagnosticSoftwareDecoder;

impl DiagnosticSoftwareDecoder {
    pub fn new() -> Self {
        Self
    }
}

impl VideoDecoder for DiagnosticSoftwareDecoder {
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

        // Config frames hold SPS/PPS/avcC metadata rather than coded pictures.
        if frame.kind == FrameKind::Config {
            let rendered = synthesize_yuv420_test_frame(
                frame.index,
                frame.gop_index,
                frame.pts_ms,
                false,
                &frame.summary,
            );
            return DecodeState::Ready(rendered);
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

        let corrupted = frame.is_corrupted || frame.is_error_propagated;
        let yuv = synthesize_yuv420_test_frame(
            frame.index,
            frame.gop_index,
            frame.pts_ms,
            corrupted,
            &frame.summary,
        );

        if corrupted {
            let reason = if frame.is_corrupted {
                format!(
                    "Bitstream error at frame #{}: {}",
                    frame.index, frame.summary
                )
            } else {
                format!(
                    "Reference-chain error propagated in GOP #{} (select previous IDR to clear)",
                    frame.gop_index
                )
            };
            DecodeState::CorruptedBestEffort { frame: yuv, reason }
        } else {
            DecodeState::Ready(yuv)
        }
    }
}

impl AudioDecoder for DiagnosticSoftwareDecoder {
    fn decode_audio(
        &mut self,
        session: &AnalysisSession,
        frame_id: FrameId,
    ) -> DecodeResult<DecodedAudioChunk> {
        let frame = session
            .frame(frame_id)
            .ok_or(DecodeError::FrameNotFound(frame_id.0))?;
        let track = session.track(frame.track_id);
        if track.map(|t| t.kind != TrackKind::Audio).unwrap_or(true) {
            return Err(DecodeError::UnsupportedTrack(format!(
                "frame #{} is not audio",
                frame.index
            )));
        }

        let sample_rate = track.and_then(|t| t.sample_rate).unwrap_or(48_000);
        let channels = track.and_then(|t| t.channels).unwrap_or(2);
        let num_samples = 512usize;
        let phase = (frame.index as f32) * 0.7;
        let samples = (0..num_samples)
            .map(|i| {
                let t = i as f32 / sample_rate as f32;
                let amp = if frame.is_corrupted { 0.98 } else { 0.45 };
                ((440.0 * std::f32::consts::TAU * t) + phase).sin() * amp
            })
            .collect();

        Ok(DecodedAudioChunk {
            sample_rate,
            channels,
            samples,
        })
    }
}

fn synthesize_yuv420_test_frame(
    frame_idx: usize,
    gop_idx: u32,
    pts_ms: i64,
    corrupted: bool,
    label: &str,
) -> DecodedVideoFrame {
    const W: u32 = 320;
    const H: u32 = 180;
    let w = W as usize;
    let h = H as usize;
    let uv_w = w / 2;
    let uv_h = h / 2;

    let mut y_plane = vec![16u8; w * h];
    let mut u_plane = vec![128u8; uv_w * uv_h];
    let mut v_plane = vec![128u8; uv_w * uv_h];

    let bar_x = (frame_idx * 18) % w;

    for py in 0..h {
        for px in 0..w {
            let color_band = (px * 6) / w;
            let base_y: u8 = match color_band {
                0 => 220, // white
                1 => 195, // yellow
                2 => 160, // cyan
                3 => 135, // green
                4 => 105, // magenta
                _ => 72,  // blue/indigo
            };
            let pulse = ((py as i32 * 40) / h as i32).clamp(0, 40) as u8;
            let mut luma = base_y.saturating_sub(pulse);

            // Moving vertical sweep bar per frame index so keyboard scrubbing shows motion.
            if px.abs_diff(bar_x) < 6 {
                luma = 235;
            }

            // Simulate blocky P-frame concealment corruption across lower half.
            if corrupted && py > h / 2 && ((px / 16 + py / 16) % 2 == 0) {
                luma = (((px ^ py) + frame_idx * 37) & 0xff) as u8;
            }

            y_plane[py * w + px] = luma;
        }
    }

    for uy in 0..uv_h {
        for ux in 0..uv_w {
            let band = (ux * 6) / uv_w;
            let (mut u, mut v) = match band {
                0 => (128u8, 128u8),
                1 => (44, 142),
                2 => (156, 44),
                3 => (72, 58),
                4 => (184, 198),
                _ => (212, 118),
            };
            if gop_idx > 1 {
                u = u.saturating_add(10);
            }
            if corrupted && uy > uv_h / 2 && ((ux / 8 + uy / 8) % 2 == 0) {
                u = 220;
                v = 235;
            }
            u_plane[uy * uv_w + ux] = u;
            v_plane[uy * uv_w + ux] = v;
        }
    }

    DecodedVideoFrame {
        width: W,
        height: H,
        y_plane,
        u_plane,
        v_plane,
        pts_ms,
        label: label.to_owned(),
    }
}
