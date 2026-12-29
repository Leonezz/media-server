//! Packet-local audio indexing shared by the file reader and live captures.
//! Only the demuxer knows which occurrence of a repeated payload it delivered.

use std::{collections::HashMap, ops::Range};

use media_core::MediaFrame as StreamMediaFrame;
use mpegts_adapter::{PacketSliceRef, sub_slices_in_payload};
use tokio_util::bytes::Bytes;

use super::{
    MpegTsFrameRecord, MpegUnitSpec, append_track, frame_time_90k,
    source::{Continuity, PacketMap},
    span_of,
};
use crate::{
    AnalyzerError, AnalyzerResult, CodecKind, DemuxedAudio, FrameId, FrameKind, MediaFrame,
    PacketId, SubUnit, SubUnitId, TrackId, TrackKind,
    audio::identify,
    codecs,
    ingest::{IngestDraft, link_packets},
    targets, units,
};

/// The packet IDs refer to the capture. Sequence numbers and the offsets
/// inside each 188-byte packet come directly from one demuxer.
pub struct AudioTransport<'a> {
    pub pid: u16,
    pub discontinuity_sequence: Option<u64>,
    pub after_discontinuity: bool,
    pub pts_ticks_rel: u64,
    pub packet_ids: Vec<PacketId>,
    pub packet_seqs: &'a [u64],
    pub pes_header: Option<&'a PacketSliceRef>,
    pub framed_slices: &'a [PacketSliceRef],
    pub payload_slices: &'a [PacketSliceRef],
}

#[derive(Clone, Debug)]
pub(super) enum AudioPayload {
    /// The sample and its codec unit share one set of physical fragments.
    Unit(SubUnitId),
    Opaque(Vec<Range<usize>>),
}

#[derive(Default)]
pub struct AudioIndex {
    tracks: HashMap<u16, AudioTrack>,
}

struct AudioTrack {
    id: TrackId,
    audio: DemuxedAudio,
    continuity: Continuity,
}

pub(super) fn invalid_source() -> AnalyzerError {
    AnalyzerError::InvalidRange("Incomplete or inconsistent MPEG-TS audio source".into())
}

struct Fragments {
    packet: PacketId,
    ranges: Vec<Range<usize>>,
}

struct Sample {
    bytes: Range<usize>,
    pes: Option<Fragments>,
    opus: Option<Fragments>,
    payload: Fragments,
}

impl AudioTransport<'_> {
    /// Validate all evidence before changing the track, clock or unit index.
    fn locate(
        &self,
        draft: &IngestDraft,
        map: &PacketMap<'_>,
        payload: &[u8],
        codec: &CodecKind,
        read: &impl Fn(Range<usize>) -> AnalyzerResult<Bytes>,
    ) -> AnalyzerResult<Sample> {
        let fragments = |slices: &[PacketSliceRef]| -> AnalyzerResult<Fragments> {
            Ok(Fragments {
                packet: map.packet(slices.first().ok_or_else(invalid_source)?)?,
                ranges: map.ranges(draft, slices)?,
            })
        };
        let framed = map.ranges(draft, self.framed_slices)?;
        let size = framed.iter().map(Range::len).sum::<usize>();
        let prefix = size.checked_sub(payload.len()).ok_or_else(invalid_source)?;
        if sub_slices_in_payload(self.framed_slices, prefix..size) != self.payload_slices {
            return Err(invalid_source());
        }
        let raw = fragments(self.payload_slices)?;
        let mut remaining = payload;
        for range in &raw.ranges {
            let bytes = read(range.clone())?;
            if bytes.len() != range.len() {
                return Err(invalid_source());
            }
            remaining = remaining
                .strip_prefix(bytes.as_ref())
                .ok_or_else(invalid_source)?;
        }
        if !remaining.is_empty() {
            return Err(invalid_source());
        }
        let pes = if let Some(header) = self.pes_header {
            let first = self.framed_slices.first().ok_or_else(invalid_source)?;
            if header.packet_seq != first.packet_seq
                || header.byte_range.end > first.byte_range.start
            {
                return Err(invalid_source());
            }
            Some(fragments(std::slice::from_ref(header))?)
        } else {
            None
        };
        let opus = if *codec == codecs::OPUS {
            Some(fragments(&sub_slices_in_payload(
                self.framed_slices,
                0..prefix,
            ))?)
        } else {
            None
        };
        Ok(Sample {
            bytes: span_of(&framed),
            pes,
            opus,
            payload: raw,
        })
    }
}

impl Sample {
    fn project(
        self,
        draft: &mut IngestDraft,
        frame_id: FrameId,
        rec: &crate::DemuxedRecord,
        projected_units: &mut Vec<MpegUnitSpec>,
    ) -> AudioPayload {
        for (part, kind, target, label) in [
            (
                self.pes,
                units::MPEGTS_PES_HEADER,
                targets::MPEGTS_PES_HEADER,
                "PES Header",
            ),
            (
                self.opus,
                units::MPEGTS_OPUS_HEADER,
                targets::MPEGTS_OPUS_HEADER,
                "Opus TS Header",
            ),
        ] {
            let Some(part) = part else {
                continue;
            };
            let id = SubUnitId(draft.sub_units.len() as u32);
            let span = span_of(&part.ranges);
            let len = part.ranges.iter().map(Range::len).sum::<usize>();
            draft.sub_units.push(SubUnit {
                id,
                frame_id,
                kind,
                label: format!("{label} ({len}B)"),
                byte_range: span.clone(),
                inspect_target: target,
            });
            projected_units.push(MpegUnitSpec {
                unit: id,
                packet: Some(part.packet),
                target,
                ranges: part.ranges,
                span,
            });
        }
        let Fragments { packet, ranges } = self.payload;
        let payload_range = span_of(&ranges);
        let ids = rec.index_units(draft, frame_id, payload_range.clone());
        if let Some(&id) = ids.first() {
            projected_units.push(MpegUnitSpec {
                unit: id,
                packet: Some(packet),
                target: draft.sub_units[id.0 as usize].inspect_target,
                ranges,
                span: payload_range,
            });
            AudioPayload::Unit(id)
        } else {
            AudioPayload::Opaque(ranges)
        }
    }
}

impl AudioIndex {
    /// A rejected live sample interrupts decoder history. A lost configuration
    /// also invalidates the effective declaration until another one arrives.
    /// Without a source PID, any audio track could have lost this frame.
    pub fn discard(&mut self, pid: Option<u16>, is_config: bool) {
        let skip = |track: &mut AudioTrack| {
            track.continuity.gap();
            if is_config {
                track.audio = DemuxedAudio::default();
            }
        };
        if let Some(pid) = pid {
            if let Some(track) = self.tracks.get_mut(&pid) {
                skip(track);
            }
        } else {
            self.tracks.values_mut().for_each(skip);
        }
    }

    fn track(&mut self, draft: &mut IngestDraft, pid: u16, codec: &CodecKind) -> &mut AudioTrack {
        if self
            .tracks
            .get(&pid)
            .is_some_and(|t| draft.tracks[t.id.0 as usize].codec != *codec)
        {
            self.tracks.remove(&pid);
        }
        self.tracks.entry(pid).or_insert_with(|| AudioTrack {
            id: append_track(
                draft,
                TrackKind::Audio,
                pid,
                codec.clone(),
                format!("Audio ({}, PID 0x{pid:04x})", codec.short_name()),
            ),
            audio: DemuxedAudio::default(),
            continuity: Continuity::default(),
        })
    }

    pub fn index(
        &mut self,
        draft: &mut IngestDraft,
        media: StreamMediaFrame,
        origin: AudioTransport<'_>,
        read: &impl Fn(Range<usize>) -> AnalyzerResult<Bytes>,
    ) -> AnalyzerResult<FrameKind> {
        let map = PacketMap::try_new(draft, origin.packet_seqs, &origin.packet_ids)?;
        let frame_id = FrameId(draft.frames.len() as u32);
        let pts_ns = media.get_presentation_timestamp_ns();
        let dts_ns = media.get_decode_timestamp_ns();
        let pid = origin.pid;
        let sequence = origin.discontinuity_sequence;
        let recovered = origin.after_discontinuity;
        let mut projected_units = Vec::new();
        let mut byte_range = 0..0;
        let mut payload_range = 0..0;
        let mut audio_payload = None;
        let (track_id, rec, epoch, config) = match media {
            StreamMediaFrame::AudioConfig {
                config,
                audio_format,
                ..
            } => {
                if origin.pes_header.is_some()
                    || !origin.framed_slices.is_empty()
                    || !origin.payload_slices.is_empty()
                {
                    return Err(invalid_source());
                }
                let state = self.track(draft, pid, &identify(config.as_ref().into()));
                let rec = state
                    .audio
                    .configure(draft, frame_id, audio_format, *config);
                let epoch = state
                    .continuity
                    .announce(state.id, pid, sequence, recovered);
                (state.id, rec, epoch, None)
            }
            StreamMediaFrame::Audio {
                frame_info,
                payload,
            } => {
                let codec = identify(frame_info.codec_id);
                let sample = origin.locate(draft, &map, &payload, &codec, read)?;
                let state = self.track(draft, pid, &codec);
                let rec = state.audio.sample(draft, &frame_info, &payload);
                byte_range = sample.bytes.clone();
                payload_range = span_of(&sample.payload.ranges);
                audio_payload = Some(sample.project(draft, frame_id, &rec, &mut projected_units));
                let (epoch, _) = state.continuity.commit(state.id, pid, sequence, recovered);
                (state.id, rec, epoch, state.audio.configuration())
            }
            _ => return Err(invalid_source()),
        };
        let is_config = rec.kind == FrameKind::Config;
        let track = &mut draft.tracks[track_id.0 as usize];
        if !rec.damaged {
            track.sample_rate = Some(rec.rate);
            track.channels = Some(rec.channels);
        }
        draft
            .frame_times
            .insert(frame_id, frame_time_90k(origin.pts_ticks_rel));
        draft.frames.push(MediaFrame {
            id: frame_id,
            track_id,
            index: draft.frames.len(),
            kind: rec.kind,
            codec: rec.codec,
            dts_ms: (dts_ns / 1_000_000) as i64,
            pts_ms: (pts_ns / 1_000_000) as i64,
            cts_ms: 0,
            duration_ms: rec.duration_ms,
            byte_range,
            payload_range,
            gop_index: 0,
            sub_units: projected_units.iter().map(|spec| spec.unit).collect(),
            packet_ids: Vec::new(),
            is_corrupted: rec.damaged || (!is_config && recovered),
            is_error_propagated: false,
            summary: rec.summary,
        });
        draft.container_configs.mpegts.frames.insert(
            frame_id,
            MpegTsFrameRecord {
                dts_ns,
                pts_ns,
                epoch,
                config,
                is_config,
                projected_units,
                audio_payload,
            },
        );
        link_packets(draft, frame_id, origin.packet_ids);
        Ok(rec.kind)
    }
}
