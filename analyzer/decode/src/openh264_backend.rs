use analyzer_core::{
    AnalysisSession, ByteBacking, FrameId, FrameKind, InputFormat, SourceId, SubUnitKind, TrackId,
    ingest::pcap::h264_units,
};
use openh264::{decoder::Decoder, formats::YUVSource};

use crate::frame::DecodedVideoFrame;

// Preserve the original module path for existing users.
pub use crate::video::HybridVideoDecoder;

/// Incremental H.264 decoder. Only a picture produced for the requested access unit
/// can reach the inspector, probe, or thumbnail cache.
#[derive(Default)]
pub(crate) struct OpenH264Decoder {
    decoder: Option<Decoder>,
    cursor: Option<DecodeCursor>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DecodeCursor {
    source_id: SourceId,
    revision: u64,
    track_id: TrackId,
    gop_index: u32,
    last_frame_id: FrameId,
}

impl OpenH264Decoder {
    pub(crate) fn decode(
        &mut self,
        session: &AnalysisSession,
        target_frame_id: FrameId,
        mut cancelled: impl FnMut() -> bool,
    ) -> Option<DecodedVideoFrame> {
        let target_frame = session.frame(target_frame_id)?;
        let track_id = target_frame.track_id;
        let key_id = session.nearest_keyframe_before(target_frame_id)?;
        let key_idx = key_id.0 as usize;
        let target_idx = target_frame_id.0 as usize;

        // Check whether we can step forward incrementally inside the already-initialized GOP.
        let incremental_start = match self.cursor.take() {
            Some(c)
                if self.decoder.is_some()
                    && c.source_id == session.source_id
                    && (c.revision == session.revision
                        || session.append_base_revision() == Some(c.revision))
                    && (c.last_frame_id.0 as usize) >= key_idx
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
                let config_annexb = extract_h264_annexb_config(session, track_id, key_id)?;
                if !config_annexb.is_empty() {
                    dec.decode(&config_annexb).ok()?;
                    dec.flush_remaining().ok()?;
                }
                self.decoder = Some(dec);
                key_idx
            }
        };

        let dec = self.decoder.as_mut()?;

        for idx in start_idx..=target_idx {
            if cancelled() {
                return None;
            }
            let f = &session.frames[idx];
            if f.track_id != track_id
                || f.kind == FrameKind::Config
                || (idx != target_idx && f.is_corrupted)
            {
                continue;
            }
            let (annexb_au, has_picture) = extract_h264_frame_annexb(session, f.id)?;
            if annexb_au.is_empty() {
                continue;
            }
            // OpenH264 may reorder pictures. Drain the output queue *between*
            // access units so a delayed reference cannot surface as the target.
            let decoded = dec.decode(&annexb_au).ok()?;
            if idx != target_idx {
                dec.flush_remaining().ok()?;
                continue;
            }
            if !has_picture {
                return None;
            }
            let frame = copy_yuv_source(&decoded?, f.pts_ms, format!("{} (OpenH264)", f.summary));
            if !dec.flush_remaining().ok()?.is_empty() {
                return None;
            }
            self.cursor = Some(DecodeCursor {
                source_id: session.source_id,
                revision: session.revision,
                track_id,
                gop_index: target_frame.gop_index,
                last_frame_id: target_frame_id,
            });
            return Some(frame);
        }
        None
    }
}

/// The track's last advertised decoder config may belong to a later GOP.
/// Read the indexed configuration preceding this keyframe, never a future one.
fn extract_h264_annexb_config(
    session: &AnalysisSession,
    track_id: TrackId,
    key_id: FrameId,
) -> Option<Vec<u8>> {
    let configs = session.track_configs(track_id);
    let end = configs.partition_point(|id| *id < key_id);
    let mut params = Vec::new();
    let (mut sps, mut pps) = (false, false);
    for &id in configs.range(..end).rev() {
        for sub in session.sub_units_of(id) {
            match sub.kind {
                SubUnitKind::AvcDecoderConfig => {
                    let avcc = session.source.slice_bytes(sub.byte_range.clone()).ok()?;
                    return avcc_to_annexb(&avcc);
                }
                SubUnitKind::H264Nalu {
                    nal_type: kind @ (7 | 8),
                } => {
                    sps |= kind == 7;
                    pps |= kind == 8;
                    params.push(session.source.slice_bytes(sub.byte_range.clone()).ok()?);
                }
                _ => {}
            }
        }
        if sps && pps {
            break;
        }
    }
    let mut out = Vec::new();
    for param in params.into_iter().rev() {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&param);
    }
    Some(out)
}

fn avcc_to_annexb(avcc: &[u8]) -> Option<Vec<u8>> {
    if *avcc.first()? != 1 {
        return None;
    }
    let mut pos = 5;
    let mut out = Vec::new();
    for (mask, kind) in [(0x1f, 7), (0xff, 8)] {
        let count = avcc.get(pos)? & mask;
        pos += 1;
        for _ in 0..count {
            let len = u16::from_be_bytes(avcc.get(pos..pos + 2)?.try_into().ok()?) as usize;
            pos += 2;
            let unit = avcc.get(pos..pos + len)?;
            if unit.first()? & 0x9f != kind {
                return None;
            }
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(unit);
            pos += len;
        }
    }
    Some(out)
}

fn extract_h264_frame_annexb(
    session: &AnalysisSession,
    frame_id: FrameId,
) -> Option<(Vec<u8>, bool)> {
    let mut out = Vec::new();
    let mut has_picture = false;
    let mut append = |nalu: &[u8]| {
        has_picture |= nalu
            .first()
            .is_some_and(|header| matches!(header & 0x1f, 1..=5));
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nalu);
    };
    if matches!(session.format, InputFormat::Pcap | InputFormat::PcapNg) {
        for unit in h264_units(session, frame_id)? {
            match unit {
                ByteBacking::StreamSlice { layer_range, .. } => {
                    append(&session.source.slice_bytes(layer_range).ok()?);
                }
                ByteBacking::Reassembled { bytes, .. } => append(&bytes),
                ByteBacking::Redacted { .. } | ByteBacking::Http { .. } => return None,
            }
        }
    } else {
        for sub in session.sub_units_of(frame_id) {
            if matches!(sub.kind, SubUnitKind::H264Nalu { .. }) {
                append(&session.source.slice_bytes(sub.byte_range.clone()).ok()?);
            }
        }
    }
    Some((out, has_picture))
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
        hevc_blocks: None,
        source_bit_depth: 8,
        width: w as u32,
        height: h as u32,
        y_plane,
        u_plane,
        v_plane,
        pts_ms,
        label,
    }
}
