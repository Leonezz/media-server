//! OpenH264 can emit an earlier access unit or withhold a picture entirely.
//! The high-level wrapper neither accepts an input tag nor exposes the output
//! tag. Copy only the visible rows of needed pictures before the next call.
//! Never match pictures by PTS or by arrival order.

use std::{collections::VecDeque, ptr, slice};

use analyzer_core::{AnalysisSession, FrameId};
use openh264::decoder::Decoder;
use openh264_sys2::{SBufferInfo, videoFormatI420};

use super::DecodedVideoFrame;
use crate::{FrameError, errors::VideoIssue};

struct Output {
    id: FrameId,
    image: Option<DecodedVideoFrame>,
}

/// OpenH264's display queue holds at most 16 pictures. Already returned
/// pictures consume our copy budget, not a slot in the native decoder.
const REORDER_LIMIT: usize = 16;
const READY_LIMIT: usize = 16;

pub(super) struct OutputQueue {
    decoder: Decoder,
    pending: VecDeque<(FrameId, Option<DecodedVideoFrame>)>,
    pub(super) next_input: usize,
    pub(super) draining: bool,
}

impl OutputQueue {
    pub(super) fn new(next_input: usize) -> Result<Self, VideoIssue> {
        Ok(Self {
            decoder: Decoder::new()?,
            pending: VecDeque::new(),
            next_input,
            draining: false,
        })
    }

    pub(super) fn input_limit(&self, has_picture: bool) -> Option<&'static str> {
        if !has_picture || self.pending.len() < REORDER_LIMIT.min(READY_LIMIT) {
            return None;
        }
        let waiting = self
            .pending
            .iter()
            .filter(|(_, image)| image.is_none())
            .count();
        if waiting >= REORDER_LIMIT {
            Some("OpenH264 reorder window exceeded")
        } else if self.pending.len() - waiting >= READY_LIMIT {
            Some("AVC picture cache limit exceeded")
        } else {
            None
        }
    }

    pub(super) fn pop(&mut self) -> Option<(FrameId, DecodedVideoFrame)> {
        let (id, image) = self.pending.front_mut()?;
        let result = (*id, image.take()?);
        self.pending.pop_front();
        Some(result)
    }

    /// Normal decoding releases reference buffers as pictures leave the
    /// reorder queue. Flush only at the end of a replay, never after every AU.
    pub(super) fn advance(
        &mut self,
        session: &AnalysisSession,
        id: FrameId,
        input: Option<(&[u8], bool)>,
        retain: impl Fn(FrameId) -> bool,
        mut permanent: impl FnMut(),
    ) -> Result<(), FrameError> {
        if let Some((_, true)) = input {
            self.pending.push_back((id, None));
        }
        self.draining = input.is_none();
        let Some(Output {
            id: output_id,
            image,
        }) = process(
            session,
            retain,
            &mut self.decoder,
            id,
            input.map(|(bytes, _)| bytes),
            &mut permanent,
        )?
        else {
            if self.draining {
                let missing = self.pending.front().map_or(id, |p| p.0);
                return Err(
                    VideoIssue::Invalid("OpenH264 produced no picture").at(missing, "avc.drain")
                );
            }
            return Ok(());
        };
        let index = self
            .pending
            .iter()
            .position(|(key, image)| *key == output_id && image.is_none())
            .ok_or_else(|| {
                permanent();
                VideoIssue::Invalid("Unexpected AVC output").at(output_id, "avc.output")
            })?;
        if image.is_some() {
            self.pending[index].1 = image;
        } else {
            self.pending.remove(index);
        }
        Ok(())
    }
}

fn process(
    session: &AnalysisSession,
    retain: impl Fn(FrameId) -> bool,
    decoder: &mut Decoder,
    id: FrameId,
    input: Option<&[u8]>,
    permanent: &mut impl FnMut(),
) -> Result<Option<Output>, FrameError> {
    let mut dst = [ptr::null_mut(); 3];
    let mut info = SBufferInfo {
        uiInBsTimeStamp: u64::from(id.0) + 1,
        ..Default::default()
    };
    // SAFETY: the initialized, single-threaded decoder is exclusively borrowed.
    // Input is live for the call; dst has the three I420 slots requested by
    // the API. Neither operation changes the high-level decoder's parameters.
    let code = match input {
        Some(bytes) => {
            let len = i32::try_from(bytes.len())
                .map_err(|error| VideoIssue::from(error).at(id, "avc.input"))?;
            unsafe {
                decoder.raw_api().decode_frame_no_delay(
                    bytes.as_ptr(),
                    len,
                    dst.as_mut_ptr(),
                    &mut info,
                )
            }
        }
        None => unsafe { decoder.raw_api().flush_frame(dst.as_mut_ptr(), &mut info) },
    };
    if code != 0 {
        let reason = match code {
            openh264_sys2::dsFramePending => "incomplete picture",
            openh264_sys2::dsNoParamSets => "missing parameter sets",
            openh264_sys2::dsRefLost | openh264_sys2::dsRefListNullPtrs => {
                "missing reference picture"
            }
            openh264_sys2::dsBitstreamError => "invalid bitstream",
            openh264_sys2::dsOutOfMemory => "decoder buffer allocation failed",
            _ => "picture decoding failed",
        };
        // Only cache deterministic bitstream failures on a cold seek.
        if code & !0x7e == 0 {
            permanent();
        }
        let stage = if input.is_none() {
            "avc.drain"
        } else {
            "avc.decode"
        };
        return Err(VideoIssue::OpenH264 {
            status: code,
            summary: reason,
        }
        .at(id, stage));
    }
    if info.iBufferStatus == 0 {
        return Ok(None);
    }
    let tag = info
        .uiOutYuvTimeStamp
        .checked_sub(1)
        .and_then(|tag| u32::try_from(tag).ok())
        .ok_or_else(|| {
            VideoIssue::Invalid("OpenH264 output has no matching access unit tag")
                .at(id, "avc.output")
        })?;
    // A reordered output belongs to its own tag, not the input that released it.
    let id = FrameId(tag);
    if !retain(id) {
        return Ok(Some(Output { id, image: None }));
    }
    let frame = session
        .frame(id)
        .ok_or_else(|| VideoIssue::Invalid("Missing AVC output record").at(id, "avc.output"))?;
    // SAFETY: a successful picture in the default system-memory decoder
    // initializes the sSystemBuffer union member.
    let layout = unsafe { info.UsrData.sSystemBuffer };
    let (w, h) = (layout.iWidth, layout.iHeight);
    if info.iBufferStatus != 1
        || layout.iFormat != videoFormatI420
        || w <= 0
        || h <= 0
        || w % 2 != 0
        || h % 2 != 0
        || dst.iter().any(|ptr| ptr.is_null())
        || layout.iStride[0] < w
        || layout.iStride[1] < w / 2
    {
        return Err(VideoIssue::Invalid("Invalid OpenH264 I420 output layout").at(id, "avc.output"));
    }
    let (w, h) = (w as usize, h as usize);
    let [y, uv] = layout.iStride.map(|s| s as usize);
    let strides = [y, uv, uv];
    let mut planes: [Vec<u8>; 3] = Default::default();
    for c in 0..3 {
        let div = if c == 0 { 1 } else { 2 };
        let (width, rows) = (w / div, h / div);
        (rows - 1)
            .checked_mul(strides[c])
            .and_then(|n| n.checked_add(width))
            .filter(|len| *len <= isize::MAX as usize)
            .ok_or_else(|| {
                VideoIssue::Invalid("OpenH264 plane exceeds address space").at(id, "avc.output")
            })?;
        planes[c]
            .try_reserve_exact(width * rows)
            .map_err(|error| VideoIssue::from(error).at(id, "avc.output"))?;
        for row in 0..rows {
            // SAFETY: each visible I420 row is valid through the next decoder
            // call. Read no padding, including for a cropped display rectangle.
            // The stride, row extent and pointer were checked above.
            let bytes = unsafe { slice::from_raw_parts(dst[c].add(row * strides[c]), width) };
            planes[c].extend_from_slice(bytes);
        }
    }
    let [y_plane, u_plane, v_plane] = planes;
    Ok(Some(Output {
        id,
        image: Some(DecodedVideoFrame {
            layout: analyzer_playback::PlaneLayout::Yuv420,
            blocks: None,
            block_error: None,
            matrix: analyzer_playback::frame::YuvMatrix::Bt709,
            source_bit_depth: 8,
            width: w as u32,
            height: h as u32,
            y_plane,
            u_plane,
            v_plane,
            pts_ms: frame.pts_ms,
            label: format!("{} (OpenH264)", frame.summary),
        }),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    use tokio_util::bytes::Bytes;

    #[test]
    fn only_unreturned_pictures_occupy_decoder_slots() {
        let session = analyzer_inputs::Inputs::from_bytes(
            "slices.h264",
            Bytes::from_static(include_bytes!("../../tests/avc_cavlc.h264")),
            None,
        )
        .unwrap();
        let state = crate::playback().video().decode_thumbnail(
            &session,
            session.frames.last().unwrap().id,
            || false,
        );
        let image = state.frame().unwrap();
        let mut queue = OutputQueue::new(0).unwrap();
        for id in 0..REORDER_LIMIT {
            queue.pending.push_back((FrameId(id as u32), None));
        }
        assert_eq!(
            queue.input_limit(true),
            Some("OpenH264 reorder window exceeded")
        );
        assert_eq!(queue.input_limit(false), None);
        // The first frame is still delayed, but the other pictures have
        // already been copied out of OpenH264.
        for slot in queue.pending.iter_mut().skip(1) {
            slot.1 = Some(image.clone());
        }
        assert!(queue.pop().is_none());
        assert_eq!(queue.input_limit(true), None);
        queue
            .pending
            .push_back((FrameId(REORDER_LIMIT as u32), Some(image.clone())));
        assert_eq!(
            queue.input_limit(true),
            Some("AVC picture cache limit exceeded")
        );
        assert_eq!(queue.input_limit(false), None);
    }
}
