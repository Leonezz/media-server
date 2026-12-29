//! Physical source mapping shared by MPEG program and transport streams.
use std::ops::Range;

use super::{IngestDraft, NaluSample, Projection, UnitInput};
use crate::{
    ByteBacking, FrameId, InspectTarget, PacketId, SourceUnit, SubUnitId,
    errors::{AnalyzerError, AnalyzerResult},
};
use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::nalu::find_annexb_nalu_ranges;

/// Lightweight unit provenance stored inside `ContainerConfigs` and projected on demand.
#[derive(Debug, Clone)]
pub struct MpegUnitSpec {
    pub unit: SubUnitId,
    pub packet: Option<PacketId>,
    pub target: InspectTarget,
    pub ranges: Vec<Range<usize>>,
    pub span: Range<usize>,
}

impl MpegUnitSpec {
    pub(crate) fn backing(
        &self,
        source: &crate::ByteSource,
        outer_range: Range<usize>,
    ) -> AnalyzerResult<ByteBacking> {
        Ok(if let [single] = self.ranges.as_slice() {
            ByteBacking::StreamSlice {
                outer_range,
                layer_range: single.clone(),
            }
        } else {
            ByteBacking::Reassembled {
                bytes: source.gather_bytes(&self.ranges, self.span.len())?,
                source_ranges: self.ranges.clone(),
            }
        })
    }
}

pub(crate) fn read_ranges<F>(ranges: &[Range<usize>], read: &F) -> AnalyzerResult<Bytes>
where
    F: Fn(Range<usize>) -> AnalyzerResult<Bytes>,
{
    if let [single] = ranges {
        return read(single.clone());
    }
    let total: usize = ranges.iter().map(Range::len).sum();
    let mut buf = BytesMut::with_capacity(total);
    for r in ranges {
        buf.extend_from_slice(&read(r.clone())?);
    }
    Ok(buf.freeze())
}

pub(super) fn span_of(ranges: &[Range<usize>]) -> Range<usize> {
    match (ranges.first(), ranges.last()) {
        (Some(first), Some(last)) => first.start..last.end,
        _ => 0..0,
    }
}

pub(super) fn project(specs: &[MpegUnitSpec], input: UnitInput<'_>) -> Projection {
    if specs.is_empty() {
        return None;
    }
    Some(
        specs
            .iter()
            .map(|spec| {
                let outer = if input.frame.codec == crate::codecs::VVC {
                    spec.packet
                        .and_then(|p| input.packets.get(p.0 as usize))
                        .map(|p| p.byte_range.clone())
                        .unwrap_or_else(|| spec.span.clone())
                } else {
                    input.frame.byte_range.clone()
                };
                let backing = spec.backing(input.source, outer)?;
                Ok(SourceUnit {
                    unit: Some(spec.unit),
                    packet: spec.packet,
                    target: spec.target,
                    backing,
                    before: spec.span.start,
                    after: spec.span.end,
                })
            })
            .collect(),
    )
}

/// Scan in logical byte order, then project the NAL back to the packets it
/// actually intersects. A fragmented prefix or interleaved SID is not payload.
pub(super) fn index_annex_b(
    draft: &mut IngestDraft,
    frame_id: FrameId,
    is_hevc: bool,
    payload: &[u8],
    mut locate: impl FnMut(Range<usize>) -> (Option<PacketId>, Vec<Range<usize>>),
    sub_ids: &mut Vec<SubUnitId>,
    projected: &mut Vec<MpegUnitSpec>,
) -> AnalyzerResult<()> {
    let mut sample = NaluSample::default();
    for (_, range) in find_annexb_nalu_ranges(payload) {
        if range.is_empty() {
            continue;
        }
        let nal = &payload[range.clone()];
        let (packet, ranges) = locate(range);
        let unit = index_nal(draft, frame_id, is_hevc, &mut sample, nal, packet, ranges)?;
        sub_ids.push(unit.unit);
        projected.push(unit);
    }
    Ok(())
}

/// Project a known NAL boundary, including parameter-only PES observations
/// that do not own a sample or any of the surrounding elementary stream.
pub(super) fn index_nal(
    draft: &mut IngestDraft,
    frame_id: FrameId,
    is_hevc: bool,
    sample: &mut NaluSample,
    nal: &[u8],
    packet: Option<PacketId>,
    ranges: Vec<Range<usize>>,
) -> AnalyzerResult<MpegUnitSpec> {
    if ranges.iter().map(Range::len).sum::<usize>() != nal.len() {
        return Err(AnalyzerError::InvalidRange(
            "missing MPEG NAL fragment".to_owned(),
        ));
    }
    let span = span_of(&ranges);
    let id = SubUnitId(draft.sub_units.len() as u32);
    let (mut sub, _) = sample.index(id, frame_id, span.start, nal, is_hevc);
    sub.byte_range = span.clone();
    let target = sub.inspect_target;
    draft.sub_units.push(sub);
    Ok(MpegUnitSpec {
        unit: id,
        packet,
        target,
        ranges,
        span,
    })
}
