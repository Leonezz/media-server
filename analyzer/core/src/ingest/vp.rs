//! VP sample boundaries are supplied by the container or reassembler.
use codec_common::errors::CodecCommonResult;
use codec_vp8::frame::Vp8Frame;
pub use codec_vp8::vpcc::VpCodec;
use codec_vp9::config::visit_vp9_sample;
use tokio_util::bytes::Bytes;
use wire_codec::WireDecode;

use crate::{FrameId, InspectTarget, SnapshotVec, SubUnit, SubUnitId, SubUnitKind};

/// Publish the original range before validating. The caller may still open
/// Inspect on a failed sample, but cannot use it as a random access point.
pub fn index_sample(
    codec: VpCodec,
    bytes: Bytes,
    start: usize,
    frame_id: FrameId,
    units: &mut SnapshotVec<SubUnit>,
    ids: &mut Vec<SubUnitId>,
) -> CodecCommonResult<bool> {
    let mut append = |kind, inspect_target, byte_range, label| {
        let id = SubUnitId(units.len() as u32);
        units.push(SubUnit {
            id,
            frame_id,
            kind,
            inspect_target,
            label,
            byte_range,
        });
        ids.push(id);
    };
    let end = start + bytes.len();
    if codec == VpCodec::Vp8 {
        append(
            SubUnitKind::Vp8Frame,
            InspectTarget::Vp8Frame,
            start..end,
            format!("VP8 Frame ({}B)", bytes.len()),
        );
        return Ok(Vp8Frame::decode_exact(bytes)?.header.is_keyframe());
    }
    let mut offset = start;
    let mut count = 0;
    let result = visit_vp9_sample(&bytes, |index, range| {
        offset = start + range.end;
        count += 1;
        append(
            SubUnitKind::Vp9Frame,
            InspectTarget::Vp9FrameHeader,
            start + range.start..offset,
            format!("VP9 Frame #{index} ({}B)", range.len()),
        );
    });
    if count == 0 {
        append(
            SubUnitKind::Vp9Frame,
            InspectTarget::Vp9FrameHeader,
            start..end,
            "Invalid VP9 sample".into(),
        );
    } else if offset < end {
        append(
            SubUnitKind::Vp9SuperframeIndex,
            InspectTarget::Vp9SuperframeIndex,
            offset..end,
            format!("VP9 superframe index ({count} frames)"),
        );
    }
    Ok(result?.is_keyframe())
}
