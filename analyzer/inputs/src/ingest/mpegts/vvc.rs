//! Project the demuxer's committed VVC access unit into the original TS
//! packets. In particular a PES can straddle the boundary between two AUs.
use std::ops::Range;

use codec_common::video::{VideoCodecCommon, VideoFrameUnit};
use media_core::MediaFrame as StreamMediaFrame;
use mpegts_adapter::{
    PacketSliceRef, VvcAccessUnitSource, VvcNalSource, VvcPesSource, sub_slices_in_payload,
};
use mpegts_formats::{
    M2TS_PACKET_LEN, PesHeader, TS_204_PACKET_LEN, TS_PACKET_LEN, TsPacketStride,
};
use tokio_util::bytes::Bytes;
use wire_codec::WireDecode;

use super::{MpegTsFrameRecord, MpegUnitSpec, frame_time_90k, read_ranges, span_of};
use crate::{
    AnalysisSession, AnalyzerError, AnalyzerResult, FrameId, FrameKind, MediaFrame, PacketId,
    SubUnit, SubUnitId, TrackId, codecs,
    index::BuiltinSession,
    ingest::{
        IngestDraft,
        elementary::{self, VvcOrigins},
        link_packets,
    },
    targets, units, video,
};

/// All facts for one delivered sample. Packet IDs correspond to the demux
/// sequence numbers in order, even if other PIDs or HLS renditions interleave.
pub struct VvcTransport<'a> {
    pub media: &'a StreamMediaFrame,
    pub packet_ids: Vec<PacketId>,
    pub discontinuity_sequence: Option<u64>,
    pub after_discontinuity: bool,
    pub pid: u16,
    pub pts_ticks_rel: u64,
    pub dts_ticks_rel: u64,
    pub packet_seqs: &'a [u64],
    pub framed_slices: &'a [PacketSliceRef],
    pub source: VvcAccessUnitSource,
}

/// One physical PES and its exact contribution to this particular AU.
/// Timestamps are the original 33-bit values, including absent DTS.
#[derive(Debug, Clone)]
pub struct VvcPesRecord {
    pub header: MpegUnitSpec,
    pub pts: Option<u64>,
    pub dts: Option<u64>,
    pub au_range: Range<usize>,
    pub pes_range: Range<usize>,
}

/// The payload fragments are absolute source coordinates. Each NAL's Annex B
/// packet and bare NAL ranges are relative to their concatenation.
#[derive(Debug, Clone)]
pub struct VvcRecord {
    pub pid: u16,
    /// Original manifest value, independent of PID recovery within a segment.
    pub discontinuity_sequence: Option<u64>,
    pub pts_ticks_rel: u64,
    pub dts_ticks_rel: u64,
    pub payload: Vec<Range<usize>>,
    pub pes: Vec<VvcPesRecord>,
    pub nals: Vec<VvcNalSource>,
}

pub fn vvc_source(session: &AnalysisSession, frame: FrameId) -> Option<&VvcRecord> {
    session.builtin()?.container_configs.mpegts.vvc.get(&frame)
}

pub(super) fn invalid_source() -> AnalyzerError {
    AnalyzerError::InvalidRange("Incomplete or inconsistent MPEG-TS VVC source".into())
}

pub(super) fn register_track(draft: &mut IngestDraft, track: TrackId) {
    draft.tracks[track.0 as usize].timescale = mpegts_formats::TIMESCALE as u32;
    draft
        .container_configs
        .mpeg_tracks
        .entry(track)
        .or_insert_with(|| *elementary::capabilities());
}

/// Only the currently selected video PID has live parameter-set state.
/// A published session needs just the resulting physical sub-unit IDs.
#[derive(Default)]
pub struct VvcIndex {
    scope: Option<(TrackId, u16, Option<u64>)>,
    epoch: u64,
    origins: VvcOrigins,
}

struct PacketMap<'a> {
    seqs: &'a [u64],
    ids: &'a [PacketId],
}

impl PacketMap<'_> {
    fn packet(&self, slice: &PacketSliceRef) -> AnalyzerResult<PacketId> {
        self.seqs
            .binary_search(&slice.packet_seq)
            .ok()
            .and_then(|index| self.ids.get(index))
            .copied()
            .ok_or_else(invalid_source)
    }

    fn ranges(
        &self,
        draft: &IngestDraft,
        slices: &[PacketSliceRef],
    ) -> AnalyzerResult<Vec<Range<usize>>> {
        let mut ranges = Vec::with_capacity(slices.len());
        let mut end = 0;
        for slice in slices {
            let id = self.packet(slice)?;
            let packet = draft
                .packets
                .get(id.0 as usize)
                .ok_or_else(invalid_source)?;
            let shift = match packet.byte_range.len() {
                TS_PACKET_LEN | TS_204_PACKET_LEN => 0,
                M2TS_PACKET_LEN => TsPacketStride::M2ts192.ts_offset(),
                _ => return Err(invalid_source()),
            };
            if slice.byte_range.is_empty() || slice.byte_range.end > TS_PACKET_LEN {
                return Err(invalid_source());
            }
            let base = packet.byte_range.start + shift;
            let range = base + slice.byte_range.start..base + slice.byte_range.end;
            if range.start < end {
                return Err(invalid_source());
            }
            end = range.end;
            ranges.push(range);
        }
        Ok(ranges)
    }

    fn pes(
        &self,
        draft: &IngestDraft,
        parts: Vec<VvcPesSource>,
        size: usize,
        read: &impl Fn(Range<usize>) -> AnalyzerResult<Bytes>,
    ) -> AnalyzerResult<Vec<VvcPesRecord>> {
        let mut pes = Vec::with_capacity(parts.len());
        let mut cursor = 0;
        for part in parts {
            let ranges = self.ranges(draft, &part.header_slices)?;
            if part.au_range.start != cursor
                || part.au_range.is_empty()
                || part.au_range.len() != part.pes_range.len()
                || part
                    .header
                    .payload_len()
                    .is_some_and(|len| part.pes_range.end > len)
                || ranges.iter().map(Range::len).sum::<usize>() != part.header.encoded_len()
                || PesHeader::decode_exact(read_ranges(&ranges, read)?)
                    .as_ref()
                    .ok()
                    != Some(&part.header)
            {
                return Err(invalid_source());
            }
            cursor = part.au_range.end;
            pes.push(VvcPesRecord {
                header: MpegUnitSpec {
                    unit: SubUnitId((draft.sub_units.len() + pes.len()) as u32),
                    packet: Some(
                        self.packet(part.header_slices.first().ok_or_else(invalid_source)?)?,
                    ),
                    target: targets::MPEGTS_PES_HEADER,
                    span: span_of(&ranges),
                    ranges,
                },
                pts: part.header.pts.map(|v| v.get()),
                dts: part.header.dts.map(|v| v.get()),
                au_range: part.au_range,
                pes_range: part.pes_range,
            });
        }
        if cursor != size {
            return Err(invalid_source());
        }

        Ok(pes)
    }
}

impl VvcIndex {
    /// A recovery concerns the selected video PID, not a CC gap on PMT,
    /// audio, or another HLS rendition. The configuration and its picture
    /// share this epoch. Only the picture commits the transition.
    pub fn epoch_for(
        &self,
        track: TrackId,
        pid: u16,
        sequence: Option<u64>,
        after_discontinuity: bool,
    ) -> u64 {
        let Some(scope) = self.scope else {
            return sequence.unwrap_or(u64::from(after_discontinuity));
        };
        if scope == (track, pid, sequence) && !after_discontinuity {
            return self.epoch;
        }
        // A prior CC recovery may already have consumed the next manifest
        // number. Keep the local generation unique even in that case.
        self.epoch
            .saturating_add(1)
            .max(sequence.unwrap_or_default())
    }

    fn commit_epoch(
        &mut self,
        track: TrackId,
        pid: u16,
        sequence: Option<u64>,
        after_discontinuity: bool,
    ) -> u64 {
        let epoch = self.epoch_for(track, pid, sequence, after_discontinuity);
        let scope = (track, pid, sequence);
        if self.scope != Some(scope) || after_discontinuity {
            self.discard_origins();
            self.scope = Some(scope);
        }
        self.epoch = epoch;
        epoch
    }

    /// A rejected source might have carried replacement parameter sets.
    pub fn discard_origins(&mut self) {
        self.origins = VvcOrigins::default();
    }

    /// File and live ingestion use the same physical mapping. Never infer a
    /// boundary, parameter origin or time from the delivered sample bytes.
    pub fn index(
        &mut self,
        draft: &mut IngestDraft,
        track: TrackId,
        config: Option<FrameId>,
        origin: VvcTransport<'_>,
        read: &impl Fn(Range<usize>) -> AnalyzerResult<Bytes>,
    ) -> AnalyzerResult<FrameKind> {
        let StreamMediaFrame::Video {
            payload: VideoFrameUnit::Vvc { unit },
            frame_info,
        } = origin.media
        else {
            return Err(invalid_source());
        };
        let VvcTransport {
            media,
            packet_ids: packets,
            discontinuity_sequence,
            after_discontinuity,
            pid,
            pts_ticks_rel,
            dts_ticks_rel,
            packet_seqs,
            framed_slices,
            source,
        } = origin;
        if frame_info.codec_id != VideoCodecCommon::VVC
            || packet_seqs.len() != packets.len()
            || !packet_seqs.windows(2).all(|s| s[0] < s[1])
            || draft
                .tracks
                .get(track.0 as usize)
                .is_none_or(|t| t.codec != codecs::VVC)
        {
            return Err(invalid_source());
        }
        let map = PacketMap {
            seqs: packet_seqs,
            ids: &packets,
        };
        let frame_id = FrameId(draft.frames.len() as u32);
        let payload = map.ranges(draft, framed_slices)?;
        let size = payload.iter().map(Range::len).sum::<usize>();
        let pts = source
            .pes
            .first()
            .and_then(|pes| pes.header.pts)
            .ok_or_else(invalid_source)?;
        let pes = map.pes(draft, source.pes, size, read)?;
        let first = draft.sub_units.len();
        let mut children = Vec::with_capacity(pes.len() + source.nals.len());
        for part in &pes {
            let header = &part.header;
            let len = header.ranges.iter().map(Range::len).sum::<usize>();
            draft.sub_units.push(SubUnit {
                id: header.unit,
                frame_id,
                kind: units::MPEGTS_PES_HEADER,
                label: format!("PES Header ({len}B)"),
                byte_range: header.span.clone(),
                inspect_target: header.target,
            });
            children.push(header.unit);
        }
        let group = draft.sub_units.len()..draft.sub_units.len() + source.nals.len();
        let mut projected_units = Vec::with_capacity(source.nals.len());
        let mut logical = Vec::with_capacity(unit.units().len());
        let result = (|| {
            let mut reader = video::Track::default();
            let mut remaining = framed_slices;
            let mut offset = 0;
            let mut last_end = 0;
            for nal in &source.nals {
                if nal.packet.start < last_end
                    || nal.packet.end > size
                    || nal.packet.start >= nal.nal_range.start
                    || nal.nal_range.is_empty()
                    || nal.nal_range.end > nal.packet.end
                {
                    return Err(invalid_source());
                }
                last_end = nal.packet.end;
                // Skip earlier packets only once, even for many small NALs.
                while let Some((slice, rest)) = remaining.split_first()
                    && offset + slice.byte_range.len() <= nal.nal_range.start
                {
                    offset += slice.byte_range.len();
                    remaining = rest;
                }
                let slices = sub_slices_in_payload(
                    remaining,
                    nal.nal_range.start - offset..nal.nal_range.end - offset,
                );
                let ranges = map.ranges(draft, &slices)?;
                let bytes = read_ranges(&ranges, read)?;
                if bytes.len() != nal.nal_range.len() {
                    return Err(invalid_source());
                }
                let id = SubUnitId(draft.sub_units.len() as u32);
                if let Some(index) = nal.unit_index {
                    let (actual, _) = unit.units().get(index).ok_or_else(invalid_source)?;
                    let header = actual.header().to_bytes().map_err(|_| invalid_source())?;
                    if index != logical.len()
                        || bytes.strip_prefix(&header) != Some(actual.payload().as_ref())
                    {
                        return Err(invalid_source());
                    }
                    logical.push(id);
                }
                let span = span_of(&ranges);
                let result = reader.index(
                    draft.container_configs.video.get(&codecs::VVC),
                    video::Packet {
                        bytes,
                        start: span.start,
                        id: frame_id,
                        kind: FrameKind::Unit,
                        framing: video::Framing::Unit,
                        truncated: false,
                        units: &mut draft.sub_units,
                        children: &mut children,
                    },
                );
                if result.damaged || children.last() != Some(&id) {
                    return Err(invalid_source());
                }
                let sub = &mut draft.sub_units[id.0 as usize];
                sub.byte_range = span.clone();
                projected_units.push(MpegUnitSpec {
                    unit: id,
                    packet: Some(map.packet(slices.first().ok_or_else(invalid_source)?)?),
                    target: sub.inspect_target,
                    ranges,
                    span,
                });
            }
            if logical.len() != unit.units().len() || last_end != size {
                return Err(invalid_source());
            }
            draft
                .container_configs
                .video_assembly
                .attach_vvc(&draft.sub_units, group, unit, |i| logical[i])
                .ok_or_else(invalid_source)
        })();
        if let Err(error) = result {
            draft.sub_units.split_off(first);
            return Err(error);
        }
        let epoch = self.commit_epoch(track, pid, discontinuity_sequence, after_discontinuity);
        draft
            .container_configs
            .video_assembly
            .bind_vvc_origins(&mut self.origins, unit, |i| logical[i]);
        register_track(draft, track);
        let caps = draft
            .container_configs
            .mpeg_tracks
            .get_mut(&track)
            .expect("registered");
        caps.indexed = true;
        if draft
            .container_configs
            .video_assembly
            .frames()
            .last()
            .is_some_and(|f| f.record == frame_id && f.reconstruction_supported)
        {
            caps.preview_compatible = true;
            caps.reason = None;
        }
        let info = &mut draft.tracks[track.0 as usize];
        info.source_track_id = Some(pid.into());
        info.width = Some(unit.config().width());
        info.height = Some(unit.config().height());

        let dts_ns = media.get_decode_timestamp_ns();
        let pts_ns = media.get_presentation_timestamp_ns();
        let dts_ms = (dts_ns / 1_000_000) as i64;
        let pts_ms = (pts_ns / 1_000_000) as i64;
        let time = crate::FrameTime {
            ticks: pts.get(),
            ..frame_time_90k(pts_ticks_rel)
        };
        draft.frame_times.insert(frame_id, time);
        let kind = if unit.can_start_stream() {
            FrameKind::VideoKey
        } else {
            FrameKind::VideoDelta
        };
        let span = span_of(&payload);
        draft.frames.push(MediaFrame {
            id: frame_id,
            track_id: track,
            index: draft.frames.len(),
            kind,
            codec: codecs::VVC,
            dts_ms,
            pts_ms,
            cts_ms: pts_ms - dts_ms,
            duration_ms: None,
            byte_range: span.clone(),
            payload_range: span,
            gop_index: 0,
            sub_units: children,
            packet_ids: Vec::new(),
            // The adapter discards the damaged picture and resumes at a
            // complete IDR. A recovery boundary is not a loss in this AU.
            is_corrupted: false,
            is_error_propagated: false,
            summary: format!(
                "VVC {} (PID 0x{pid:04x})",
                if unit.can_start_stream() {
                    "Keyframe"
                } else {
                    "Frame"
                }
            ),
        });
        draft.container_configs.mpegts.frames.insert(
            frame_id,
            MpegTsFrameRecord {
                dts_ns,
                pts_ns,
                epoch,
                config,
                is_config: false,
                projected_units,
                audio_fragments: None,
            },
        );
        draft.container_configs.mpegts.vvc.insert(
            frame_id,
            VvcRecord {
                pid,
                discontinuity_sequence,
                pts_ticks_rel,
                dts_ticks_rel,
                payload,
                pes,
                nals: source.nals,
            },
        );
        link_packets(draft, frame_id, packets);
        Ok(kind)
    }
}

#[cfg(test)]
#[test]
fn vvc_local_recovery_and_manifest_discontinuity_have_distinct_epochs() {
    let mut state = VvcIndex::default();
    let track = TrackId(0);
    let pid = mpegts_adapter::DEFAULT_VIDEO_PID;
    for (sequence, recovered, expected) in [
        (17, false, 17),
        (17, true, 18),
        (18, true, 19),
        (18, false, 19),
        (23, true, 23),
    ] {
        let configuration = state.epoch_for(track, pid, Some(sequence), recovered);
        let picture = state.commit_epoch(track, pid, Some(sequence), recovered);
        assert_eq!(configuration, picture);
        assert_eq!(picture, expected);
    }
}
