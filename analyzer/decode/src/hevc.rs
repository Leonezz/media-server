//! HEVC picture reconstruction. The codec index owns parameter selection,
//! access-unit boundaries and open-GOP dependencies, independently of pixels.

use analyzer_core::{
    AnalysisSession, CodecKind, FrameId, MediaFrame, PictureDetails, PictureReferences, SourceId,
    TrackId,
};
use codec_hevc::{nalu::HevcNalUnit, params::HevcChromaFormatIdc, slice::DecoderParameterSets};
use rust_h265::{Decoder, Frame, PixelData, parse_nal};
use wire_codec::WireEncode;

use crate::DecodedVideoFrame;

#[derive(Default)]
pub(crate) struct HevcDecoder {
    replay: Option<Box<Replay>>,
}

struct Replay {
    decoder: Decoder,
    active: [Option<HevcNalUnit>; 3],
    source: SourceId,
    revision: u64,
    track: TrackId,
    start: FrameId,
    last: Option<FrameId>,
    poc_offset: i64,
}

fn decode_start(picture: &PictureReferences) -> Option<FrameId> {
    match picture.details {
        PictureDetails::Hevc { decode_start, .. } => decode_start,
        _ => None,
    }
}

impl HevcDecoder {
    pub(crate) fn decode(
        &mut self,
        session: &AnalysisSession,
        target: &MediaFrame,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<DecodedVideoFrame, String> {
        let picture = session.picture_references(target.id).ok_or_else(|| {
            session
                .reference_error(target.id)
                .unwrap_or("Missing HEVC slice or parameter sets")
                .to_owned()
        })?;
        let start = decode_start(picture)
            .ok_or("HEVC RASL skipped at random access: preceding GOP unavailable")?;

        // Taking the cursor makes cancellation or a partially decoded slice
        // discard the entire prediction state. Publish only after a full AU.
        let mut replay = self
            .replay
            .take()
            .filter(|r| {
                r.source == session.source_id
                    && r.track == target.track_id
                    && (r.revision == session.revision
                        || session.append_base_revision() == Some(r.revision))
                    && r.start == start
                    && r.last.is_some_and(|id| id < target.id)
            })
            .unwrap_or_else(|| {
                Box::new(Replay {
                    decoder: Decoder::new(),
                    active: Default::default(),
                    source: session.source_id,
                    revision: session.revision,
                    track: target.track_id,
                    start,
                    last: None,
                    poc_offset: 0,
                })
            });
        let ids = session.track_frames(target.track_id);
        let begin = ids.partition_point(|&id| replay.last.map_or(id < start, |last| id <= last));
        for &id in ids.range(begin..).take_while(|&&id| id <= target.id) {
            if cancelled() {
                return Err("HEVC seek cancelled".into());
            }
            let frame = session.frame(id).ok_or("Missing HEVC access unit")?;
            if frame.is_corrupted || frame.codec != CodecKind::Hevc {
                return Err(format!(
                    "Cannot replay HEVC across damaged or incompatible frame #{}",
                    id.0
                ));
            }
            let Some(picture) = session.picture_references(id) else {
                if let Some(error) = session.reference_error(id) {
                    return Err(format!("HEVC frame #{}: {error}", id.0));
                }
                // Standalone parameter sets, SEI and delimiters have no pixels.
                continue;
            };
            // Starting at a CRA omits its leading RASLs. Seeking directly to
            // one of them instead starts at the previous IRAP, when available.
            if decode_start(picture).is_none_or(|anchor| anchor < start) {
                continue;
            }
            if picture.missing_slot_count() != 0 {
                return Err(format!("Missing HEVC reference for frame #{}", id.0));
            }
            let params = session
                .hevc_decoder_parameters(id)
                .ok_or("Missing HEVC SPS or PPS")?;
            let decoded = replay
                .picture(session, frame, picture, &params, &mut cancelled)
                .map_err(|e| format!("HEVC frame #{}: {e}", id.0))?;
            if id == target.id {
                let pixels = preview(decoded, target)?;
                replay.last = Some(id);
                replay.revision = session.revision;
                self.replay = Some(replay);
                return Ok(pixels);
            }
        }
        Err("No HEVC picture for the requested frame".into())
    }
}

impl Replay {
    fn submit(&mut self, raw: &[u8]) -> Result<(), String> {
        let nal = parse_nal(raw).ok_or("Invalid NAL header")?;
        if self
            .decoder
            .decode_nal(&nal)
            .map_err(|e| e.to_string())?
            .is_some()
        {
            return Err("Multiple pictures in one access unit".into());
        }
        Ok(())
    }

    fn picture(
        &mut self,
        session: &AnalysisSession,
        frame: &MediaFrame,
        picture: &PictureReferences,
        params: &DecoderParameterSets<'_>,
        cancelled: &mut impl FnMut() -> bool,
    ) -> Result<Frame, String> {
        let sps = params.sequence;
        if sps.chroma_format_idc != HevcChromaFormatIdc::Chroma420
            || sps.bit_depth_luma != sps.bit_depth_chroma
            || !matches!(sps.bit_depth_luma.get(), 8 | 10 | 12)
        {
            return Err("Preview requires 4:2:0 with 8, 10 or 12 bits per component".into());
        }
        // A repeated header is common at each IRAP. Send only the selected
        // chain, preserving unparsed fields such as scaling-list coefficients.
        for (i, set) in [params.vps, Some(params.sps), Some(params.pps)]
            .into_iter()
            .enumerate()
        {
            if let Some(nalu) = set
                && self.active[i].as_ref() != Some(nalu)
            {
                self.submit(&nalu.encode_to_bytes().map_err(|e| e.to_string())?)?;
                self.active[i] = Some(nalu.clone());
            }
        }
        for slice in &picture.slices {
            if cancelled() {
                return Err("HEVC seek cancelled".into());
            }
            let unit = session
                .sub_unit(slice.sub_unit_id)
                .ok_or("Missing HEVC slice")?;
            let raw = session
                .source
                .slice_bytes(unit.byte_range.clone())
                .map_err(|e| e.to_string())?;
            self.submit(&raw)?;
        }

        // Single-threaded decoding order, one drain per indexed picture, never
        // per slice. The DPB survives this drain. A cold CRA starts at POC LSB.
        let decoded = self
            .decoder
            .flush()
            .ok_or("No output for this access unit")?;
        if frame.id == self.start {
            self.poc_offset = picture.poc - picture.poc.rem_euclid(1i64 << params.poc_lsb_bits);
        }
        if self.poc_offset + i64::from(decoded.pic_order_cnt) != picture.poc
            || decoded.width != sps.cropped_width()
            || decoded.height != sps.cropped_height()
            || decoded.bit_depth != sps.bit_depth_luma.get()
            || decoded.chroma_format_idc != 1
        {
            return Err("Decoder output does not match the indexed picture".into());
        }
        Ok(decoded)
    }
}

fn preview(decoded: Frame, target: &MediaFrame) -> Result<DecodedVideoFrame, String> {
    let depth = decoded.bit_depth;
    let plane = |data: PixelData, size| {
        if data.len() != size {
            return Err("Unexpected HEVC plane length".to_owned());
        }
        match data {
            PixelData::U8(bytes) if depth == 8 => Ok(bytes),
            PixelData::U16(samples) if depth > 8 => Ok(samples
                .into_iter()
                .map(|v| (v >> (depth - 8)) as u8)
                .collect()),
            _ => Err("Unexpected HEVC pixel format".to_owned()),
        }
    };
    let w = decoded.width as usize;
    let h = decoded.height as usize;
    let chroma = w.div_ceil(2) * h.div_ceil(2);
    Ok(DecodedVideoFrame {
        width: decoded.width,
        height: decoded.height,
        source_bit_depth: depth,
        y_plane: plane(decoded.y, w * h)?,
        u_plane: plane(decoded.u, chroma)?,
        v_plane: plane(decoded.v, chroma)?,
        pts_ms: target.pts_ms,
        label: format!("{} (rust_h265, {depth}-bit)", target.summary),
    })
}
