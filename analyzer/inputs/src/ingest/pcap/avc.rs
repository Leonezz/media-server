//! A capture owns RTP packet coordinates. Only complete, contiguous NALs
//! can own a physical sub-unit. FU-A constructs its first byte from two fields.
use std::{collections::HashMap, ops::Range};

use codec_h264::nalu_type::NALUType;
use rtp_formats::{
    codec::h264::{
        RtpH264NalUnit,
        aggregation::{AggregatedHeader, AggregatedPayload},
        fragmented::FragmentedUnit,
    },
    packet::RtpTrivialPacket,
};
use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::WireDecode;

use crate::{
    AnalyzerError, AnalyzerResult, ByteBacking, ByteSource, FrameKind, MediaFrame, SnapshotVec,
    SourceUnit, SubUnit, SubUnitId, SubUnitKind, TrackId,
    ingest::{IngestDraft, NaluSample, UnitInput},
};

const MAX_AU_BYTES: usize = 64 << 20;
const MAX_AU_PACKETS: usize = 65_536;
const MAX_AU_NALS: usize = 65_536;

#[derive(Default)]
pub(super) struct RtpH264AccessUnit {
    units: Vec<ByteBacking>,
    next: Option<(u32, u32, u8, u16)>,
    fragment: BytesMut,
    source_ranges: Vec<Range<usize>>,
    size: usize,
}

impl RtpH264AccessUnit {
    pub(super) fn finish(self) -> Option<Vec<ByteBacking>> {
        (self.fragment.is_empty() && !self.units.is_empty()).then_some(self.units)
    }

    pub(super) fn push(&mut self, packet: Range<usize>, raw: Bytes) -> Option<()> {
        let rtp = RtpTrivialPacket::decode_exact(raw).ok()?;
        let header = &rtp.header;
        let identity = (
            header.ssrc,
            header.timestamp,
            header.payload_type(),
            header.sequence_number,
        );
        if self.next.is_some_and(|expected| expected != identity) {
            return None;
        }
        self.next = Some((
            header.ssrc,
            header.timestamp,
            header.payload_type(),
            header.sequence_number.wrapping_add(1),
        ));
        let offset = packet.start + header.encoded_len();
        let len = rtp.payload.len();
        // Bound work even when the sender never advances its RTP timestamp.
        self.size = self.size.checked_add(len)?;
        if self.size > MAX_AU_BYTES
            || len > usize::from(u16::MAX)
            || self.units.len() >= MAX_AU_NALS
        {
            return None;
        }
        // Reject forbidden indicators before converting them to typed RTP
        // headers. The same wire grammar supplies packet inspection and ranges.
        if rtp.payload.first()? & 0x80 != 0 {
            return None;
        }
        let payload = RtpH264NalUnit::decode_exact(rtp.payload).ok()?;
        match payload {
            RtpH264NalUnit::SingleNalu(_) if self.fragment.is_empty() => {
                self.units.push(ByteBacking::StreamSlice {
                    outer_range: packet,
                    layer_range: offset..offset + len,
                });
            }
            RtpH264NalUnit::Aggregated(aggregation) if self.fragment.is_empty() => {
                let AggregatedPayload::StapA(stap) = aggregation.payload else {
                    return None;
                };
                if stap.nal_units.is_empty()
                    || stap.nal_units.len() > MAX_AU_NALS - self.units.len()
                {
                    return None;
                }
                let mut pos = offset + AggregatedHeader::LEN;
                for nal in stap.nal_units {
                    if !matches!(u8::from(nal.header.nal_unit_type), 1..=23) {
                        return None;
                    }
                    pos += size_of::<u16>(); // STAP size precedes each NAL
                    let end = pos + nal.encoded_len();
                    self.units.push(ByteBacking::StreamSlice {
                        outer_range: packet.clone(),
                        layer_range: pos..end,
                    });
                    pos = end;
                }
            }
            RtpH264NalUnit::Fragmented(FragmentedUnit::FuA(fragment)) => {
                let fu = fragment.fu_header;
                let nal = (fragment.indicator.nal_ref_idc << 5) | fu.nalu_type;
                if fu.reserved_bit
                    || (fu.start_bit && fu.end_bit)
                    || !(1..=23).contains(&fu.nalu_type)
                    || fu.start_bit != self.fragment.is_empty()
                    || self.fragment.first().is_some_and(|first| *first != nal)
                {
                    return None;
                }
                if fu.start_bit {
                    self.fragment.extend_from_slice(&[nal]);
                }
                self.fragment.extend_from_slice(&fragment.payload);
                self.source_ranges.push(offset..offset + len);
                if fu.end_bit {
                    self.units.push(ByteBacking::Reassembled {
                        bytes: self.fragment.split().freeze(),
                        source_ranges: std::mem::take(&mut self.source_ranges),
                    });
                }
            }
            _ => return None,
        }
        Some(())
    }
}

fn packets<'a>(
    frame: &'a MediaFrame,
    units: &'a SnapshotVec<SubUnit>,
) -> impl Iterator<Item = &'a SubUnit> {
    frame.sub_units.iter().filter_map(move |id| {
        let unit = units.get(id.0 as usize)?;
        matches!(
            unit.kind,
            SubUnitKind::Packet {
                schema: crate::units::RTP_PACKET,
                ..
            }
        )
        .then_some(unit)
    })
}

fn assemble(input: UnitInput<'_>) -> Option<Vec<ByteBacking>> {
    let UnitInput {
        source,
        frame,
        units,
        packets: owners,
        time,
    } = input;
    if frame.packet_ids.len() > MAX_AU_PACKETS
        || frame.sub_units.len() > MAX_AU_PACKETS + MAX_AU_NALS
    {
        return None;
    }
    let time = time?;
    if !matches!(time.domain, crate::ClockDomain::RtpClock { .. }) {
        return None;
    }
    let mut au = RtpH264AccessUnit::default();
    let mut ids = frame.packet_ids.iter();
    for unit in packets(frame, units) {
        let &id = ids.next()?;
        let owner = owners.get(id.0 as usize)?;
        let SubUnitKind::Packet { seq, pt, .. } = unit.kind else {
            return None;
        };
        if owner.id != id
            || owner.frame_id != Some(frame.id)
            || unit.frame_id != frame.id
            || owner.byte_range != unit.byte_range
            || owner.seq != Some(u32::from(seq))
        {
            return None;
        }
        let range = owner.byte_range.clone();
        au.push(range.clone(), source.slice_bytes(range).ok()?)?;
        let (_, timestamp, payload, next) = au.next?;
        if u64::from(timestamp) != time.ticks || payload != pt || next != seq.wrapping_add(1) {
            return None;
        }
    }
    ids.next().is_none().then_some(())?;
    au.finish()
}

/// A compact binding to the original group, without a second copy of the
/// encoded video. A different or shortened group cannot replace this frame.
#[derive(Clone, Copy, Debug)]
pub(super) struct Record {
    pub(super) epoch: u64,
    track: TrackId,
    packets: usize,
    complete: bool,
}

#[derive(Default)]
struct Stream {
    next: Option<u16>,
    gop: u32,
    epoch: u64,
}

/// A marker, an SPS, or an aggregation indicator alone cannot prove random
/// access. Classify the complete group in track order, including at EOF.
pub(super) fn index(
    source: &ByteSource,
    draft: &mut IngestDraft,
    observer: &mut dyn crate::IndexObserver,
) -> AnalyzerResult<()> {
    let mut streams = HashMap::<TrackId, Stream>::new();
    let count = draft.frames.len();
    for i in 0..count {
        if i.is_multiple_of(128) {
            observer.checkpoint(crate::IndexPhase::Packets {
                processed: draft.packets.len(),
                count: draft.packets.len(),
            })?;
        }
        let frame = &draft.frames[i];
        if frame.codec != crate::codecs::AVC {
            continue;
        }
        let stream = streams.entry(frame.track_id).or_default();
        let sequence = |id: &crate::PacketId| draft.packets[id.0 as usize].seq.map(|s| s as u16);
        let first = frame.packet_ids.first().and_then(sequence);
        let gap = stream.next.is_some() && stream.next != first;
        stream.next = frame
            .packet_ids
            .last()
            .and_then(sequence)
            .map(|s| s.wrapping_add(1));
        if gap {
            stream.epoch += 1;
        }
        let complete = assemble(UnitInput::draft(source, draft, frame));
        let frame = &mut draft.frames[i];
        draft.container_configs.pcap.avc.insert(
            frame.id,
            Record {
                epoch: stream.epoch,
                track: frame.track_id,
                packets: frame.packet_ids.len(),
                complete: complete.is_some(),
            },
        );
        frame.gop_index = stream.gop;
        let Some(nals) = complete else {
            frame.is_corrupted = true;
            frame.kind = FrameKind::VideoDelta;
            stream.epoch += 1;
            continue;
        };
        // A physical slice index is an all-or-nothing projection. Publishing
        // only the contiguous slices would shift the decoder's slice ordinal.
        let contiguous = nals
            .iter()
            .all(|b| matches!(b, ByteBacking::StreamSlice { .. }));
        let mut kind = FrameKind::Unit;
        for nal in nals {
            let bytes = match &nal {
                ByteBacking::StreamSlice { layer_range, .. } => {
                    source.slice(layer_range.clone())?
                }
                ByteBacking::Reassembled { bytes, .. } => bytes.as_ref(),
                _ => unreachable!("RTP assembly returns only wire NALs and FU-A"),
            };
            let ty = NALUType::from_header_byte(bytes[0]);
            if ty == NALUType::IDRSlice {
                kind = FrameKind::VideoKey;
            } else if ty.is_vcl() && kind != FrameKind::VideoKey {
                kind = FrameKind::VideoDelta;
            } else if matches!(ty, NALUType::SPS | NALUType::PPS) && kind == FrameKind::Unit {
                kind = FrameKind::Config;
            }
            if contiguous && let ByteBacking::StreamSlice { layer_range, .. } = &nal {
                let id = SubUnitId(draft.sub_units.len() as u32);
                let mut sample = NaluSample::default();
                let (unit, _) = sample.index(id, frame.id, layer_range.start, bytes, false);
                frame.is_corrupted |= sample.damaged;
                draft.sub_units.push(unit);
                frame.sub_units.push(id);
            }
        }
        if kind == FrameKind::VideoKey {
            stream.gop = stream.gop.saturating_add(1);
        }
        frame.kind = kind;
        frame.gop_index = stream.gop;
        frame.is_corrupted |= gap && kind == FrameKind::VideoDelta;
    }
    super::PcapRecords::install(draft);
    Ok(())
}

impl Record {
    pub(super) fn project(&self, input: UnitInput<'_>) -> AnalyzerResult<Vec<SourceUnit>> {
        self.checked(input)
            .ok_or_else(|| AnalyzerError::InvalidRange("Incomplete AVC access unit".into()))
    }

    fn checked(&self, input: UnitInput<'_>) -> Option<Vec<SourceUnit>> {
        let frame = input.frame;
        if !self.complete
            || frame.track_id != self.track
            || frame.codec != crate::codecs::AVC
            || self.packets != frame.packet_ids.len()
        {
            return None;
        }
        let nals = assemble(input)?;
        let physical = nals
            .iter()
            .all(|b| matches!(b, ByteBacking::StreamSlice { .. }));
        if frame.sub_units.len() != self.packets + if physical { nals.len() } else { 0 } {
            return None;
        }
        let mut owners = frame.packet_ids.iter().copied().peekable();
        let mut units = Vec::with_capacity(nals.len());
        for (index, backing) in nals.into_iter().enumerate() {
            let (packet, before, after) = match &backing {
                ByteBacking::StreamSlice {
                    outer_range,
                    layer_range,
                } => {
                    // A STAP-A packet can own several consecutive units.
                    let packet = loop {
                        let id = *owners.peek()?;
                        let owner = input.packets.get(id.0 as usize)?;
                        if owner.byte_range == *outer_range {
                            break id;
                        }
                        owners.next();
                    };
                    (Some(packet), layer_range.start, layer_range.end)
                }
                ByteBacking::Reassembled { source_ranges, .. } => {
                    // Fragment endpoints order snapshots only. The backing
                    // remains disjoint and the reconstructed header has no ID.
                    (
                        None,
                        source_ranges.first()?.start,
                        source_ranges.last()?.end,
                    )
                }
                _ => return None,
            };
            let (unit, target) = if physical {
                let id = frame.sub_units[self.packets + index];
                let child = input.units.get(id.0 as usize)?;
                let header = *input.source.slice(before..after).ok()?.first()?;
                if child.id != id
                    || child.frame_id != frame.id
                    || child.byte_range != (before..after)
                    || !matches!(
                        child.kind,
                        SubUnitKind::Tagged {
                            schema: crate::units::H264_NALU,
                            code,
                        } if code == u8::from(NALUType::from_header_byte(header))
                    )
                {
                    return None;
                }
                (Some(id), child.inspect_target)
            } else {
                (None, crate::targets::H264_NALU)
            };
            units.push(SourceUnit {
                unit,
                packet,
                target,
                backing,
                before,
                after,
            });
        }
        Some(units)
    }
}
