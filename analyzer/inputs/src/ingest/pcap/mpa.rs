//! Static RTP/AVP MPA. Ordering and access-unit reconstruction belong to the
//! RTP libraries. This reader associates their outputs with capture offsets.
use std::{collections::VecDeque, ops::Range};

use iana_formats::rtp_parameters::from_static_payload_type;
use rtp_adapter::RtpIngestTrackEngine;
use rtp_formats::{
    codec::framed_audio::MpaPayload,
    packet::{
        RtpTrivialPacket,
        sequencer::{RtpBufferAudioItem, RtpBufferItem, RtpBufferedSequencer, RtpTrivialSequencer},
    },
    payload_types::rtp_payload_type::MPA_AUDIO,
};
use sdp_formats::{attributes::rtpmap::RtpMap, session::SDPMediaType};
use wire_codec::WireDecode;
use yams_diagnostics::Diagnostic;

use crate::{
    ByteBacking, ClockDomain, FrameTime,
    audio::{self, FrameInfo},
    ingest::IngestDraft,
    model::{
        CodecKind, FrameId, FrameKind, MediaFrame, MediaTrack, PacketId, PacketRecord, SubUnit,
        SubUnitId, TrackId, TrackKind,
    },
};

use super::AudioRecord;

#[cfg(test)]
mod tests;

struct Part {
    id: PacketId,
    data: Range<usize>,
}

pub(super) struct Stream {
    order: RtpTrivialSequencer,
    capture: Capture,
}

struct Capture {
    track_id: TrackId,
    queued: VecDeque<(u16, PacketId)>,
    reader: Box<dyn RtpBufferedSequencer + Send>,
    parts: Vec<Part>,
    last: Option<FrameId>,
    interrupted: bool,
}

impl Stream {
    pub(super) fn new(draft: &mut IngestDraft, ssrc: u32) -> Self {
        let mpa = from_static_payload_type(MPA_AUDIO).expect("static RTP/AVP MPA");
        let map = RtpMap {
            payload_type: mpa.pt,
            encoding_name: mpa.encoding_name.to_owned(),
            clock_rate: mpa.clock_rate.into(),
            encoding_params: mpa.channels.map(u64::from),
        };
        let (reader, _) =
            RtpIngestTrackEngine::depacketizer_and_initial_config(&SDPMediaType::Audio, &map, None)
                .expect("the built-in static MPA mapping must be supported");
        let track_id = TrackId(draft.tracks.len() as u32);
        draft.tracks.push(MediaTrack {
            id: track_id,
            kind: TrackKind::Audio,
            // PT 14 does not identify the MPEG layer or sample rate.
            codec: CodecKind::Unknown(mpa.encoding_name.to_owned()),
            label: format!("RTP MPA SSRC 0x{ssrc:08x}"),
            timescale: mpa.clock_rate,
            decoder_config: None,
            width: None,
            height: None,
            sample_rate: None,
            channels: None,
            source_track_id: None,
            init_packet: None,
            container_info: None,
        });
        Self {
            order: RtpTrivialSequencer::new(64, 4),
            capture: Capture {
                track_id,
                queued: VecDeque::new(),
                reader,
                parts: Vec::new(),
                last: None,
                interrupted: false,
            },
        }
    }

    pub(super) fn push(
        &mut self,
        draft: &mut IngestDraft,
        packet: RtpTrivialPacket,
        byte_range: Range<usize>,
        arrival_us: i64,
    ) {
        let h = &packet.header;
        let seq = h.sequence_number;
        let id = PacketId(draft.packets.len() as u32);
        draft.packets.push(PacketRecord {
            id,
            index: draft.packets.len(),
            arrival_us,
            // Stream Doctor correlates sequence numbers by this label.
            protocol: format!("RTP({:08x}, track #{})", h.ssrc, self.capture.track_id.0),
            seq: Some(seq.into()),
            byte_range,
            frame_id: None,
            extra_frame_ids: Vec::new(),
            inspect_target: crate::targets::RTP_PACKET,
            summary: format!("RTP MPA PT={MPA_AUDIO} seq={seq} ts={}", h.timestamp),
        });
        match self.order.enqueue_if_new(packet) {
            Ok(true) => self.capture.queued.push_back((seq, id)),
            Ok(false) => note(draft, id, "late or duplicate RTP packet"),
            Err(error) => note(draft, id, error.diagnostic_or("rtp.reorder").code()),
        }
        for packet in self.order.try_dump() {
            self.capture.ordered(draft, packet);
        }
    }

    pub(super) fn finish(mut self, draft: &mut IngestDraft) {
        for packet in self.order.finish() {
            self.capture.ordered(draft, packet);
        }
        debug_assert!(self.capture.queued.is_empty());
        self.capture.incomplete(draft);
    }
}

impl Capture {
    fn incomplete(&mut self, draft: &mut IngestDraft) {
        for part in self.parts.drain(..) {
            note(draft, part.id, "incomplete MPA frame");
            self.interrupted = true;
        }
    }

    fn ordered(&mut self, draft: &mut IngestDraft, packet: RtpTrivialPacket) {
        // Only admitted packets are held. In case of sequence-space resets,
        // an old window is released before the same number in the new one.
        let index = self
            .queued
            .iter()
            .position(|&(seq, _)| seq == packet.header.sequence_number)
            .expect("queued capture");
        let (_, id) = self.queued.remove(index).expect("matched capture");
        let body_end = draft.packets[id.0 as usize].byte_range.start
            + packet.header.encoded_len()
            + packet.payload.len();
        let body = packet.payload.clone();
        if let Err(error) = self.reader.enqueue(packet) {
            self.incomplete(draft);
            self.interrupted = true;
            note(draft, id, error.diagnostic_or("rtp.invalid_mpa").code());
            return;
        }

        // Read only the transport framing for provenance. The reader above
        // has already checked this header and owns all fragment state.
        let header = MpaPayload::decode_exact(body).expect("accepted MPA payload");
        if header.frag_offset == 0 {
            self.incomplete(draft);
        }
        self.parts.push(Part {
            id,
            data: body_end - header.data.len()..body_end,
        });
        let units = self.reader.try_dump();
        if units.is_empty() {
            return;
        }
        let parts = std::mem::take(&mut self.parts);
        let mut start = parts[0].data.start;
        for unit in units {
            let RtpBufferItem::Audio(RtpBufferAudioItem::Inband {
                config,
                timestamp,
                payload,
                ..
            }) = unit
            else {
                unreachable!("MPA reader emits only in-band audio");
            };
            let backing = if parts.len() == 1 {
                let end = start + payload.len();
                let layer_range = start..end;
                start = end;
                ByteBacking::StreamSlice {
                    outer_range: draft.packets[id.0 as usize].byte_range.clone(),
                    layer_range,
                }
            } else {
                ByteBacking::Reassembled {
                    bytes: payload.clone(),
                    source_ranges: parts.iter().map(|p| p.data.clone()).collect(),
                }
            };
            let codec = audio::identify((&config).into());
            let Some(binding) = audio::binding(&codec) else {
                note(draft, id, "unsupported MPEG audio layer");
                self.interrupted = true;
                continue;
            };
            let framing = binding.framing.expect("in-band audio framing");
            let info = match framing.read(payload) {
                Ok(info) => info,
                Err(error) => {
                    let reason = error.diagnostic_or("rtp.invalid_mpa_frame");
                    for part in &parts {
                        note(draft, part.id, reason.code());
                    }
                    self.interrupted = true;
                    continue;
                }
            };
            self.publish(draft, &parts, timestamp, binding, info, backing);
        }
    }

    fn publish(
        &mut self,
        draft: &mut IngestDraft,
        parts: &[Part],
        timestamp: u32,
        binding: &audio::Binding,
        info: FrameInfo,
        backing: ByteBacking,
    ) {
        let clock = draft.tracks[self.track_id.0 as usize].timescale;
        let mut time = FrameTime {
            domain: ClockDomain::RtpClock { clock_rate: clock },
            ticks: timestamp.into(),
            elapsed_ticks: 0,
            numerator: 1,
            denominator: clock,
        };
        let mut epoch = 0;
        if let Some(last) = self.last {
            let previous = &draft.container_configs.pcap.audio[&last];
            let last_time = draft.frame_times[&last];
            let delta = timestamp.wrapping_sub(last_time.ticks as u32);
            time.elapsed_ticks = last_time.elapsed_ticks + i128::from(delta as i32);
            let last_id = *draft.frames[last.0 as usize]
                .packet_ids
                .last()
                .expect("MPA source");
            let seq = |id: PacketId| draft.packets[id.0 as usize].seq.expect("RTP sequence") as u16;
            let gap = last_id != parts[0].id && seq(last_id).wrapping_add(1) != seq(parts[0].id);
            // RTP ticks are integral. Adjacent timestamps can round either
            // way even though the sample durations are exact.
            let rate = u64::from(previous.info.rate);
            let jump = (u64::from(delta) * rate)
                .abs_diff(u64::from(previous.info.samples) * u64::from(clock))
                > rate;
            epoch = previous.epoch
                + u64::from(
                    self.interrupted
                        || gap
                        || jump
                        || !previous.info.config.same_decoder_config(&info.config),
                );
        } else {
            let track = &mut draft.tracks[self.track_id.0 as usize];
            track.codec = binding.codec.clone();
            track.sample_rate = Some(info.rate);
            track.channels = Some(info.channels.into());
        }
        self.interrupted = false;
        let id = FrameId(draft.frames.len() as u32);
        let mut byte_range = draft.packets[parts[0].id.0 as usize].byte_range.clone();
        let mut payload_range = parts[0].data.clone();
        for part in parts {
            let packet = &mut draft.packets[part.id.0 as usize];
            if packet.frame_id.is_some() {
                packet.extra_frame_ids.push(id);
            } else {
                packet.frame_id = Some(id);
            }
            byte_range.start = byte_range.start.min(packet.byte_range.start);
            byte_range.end = byte_range.end.max(packet.byte_range.end);
            payload_range.start = payload_range.start.min(part.data.start);
            payload_range.end = payload_range.end.max(part.data.end);
        }
        if let ByteBacking::StreamSlice { layer_range, .. } = &backing {
            payload_range = layer_range.clone();
            byte_range = layer_range.clone();
        }
        let syntax = binding.sample.expect("in-band sample syntax");
        let unit = SubUnitId(draft.sub_units.len() as u32);
        draft.sub_units.push(SubUnit {
            id: unit,
            frame_id: id,
            kind: syntax.kind,
            label: syntax.label.to_owned(),
            byte_range: payload_range.clone(),
            inspect_target: syntax.target,
        });
        let pts_ms = time.micros() / 1000;
        draft.frames.push(MediaFrame {
            id,
            track_id: self.track_id,
            index: draft.frames.len(),
            kind: FrameKind::Audio,
            codec: binding.codec.clone(),
            dts_ms: pts_ms,
            pts_ms,
            cts_ms: 0,
            duration_ms: Some(i64::from(info.samples) * 1000 / i64::from(info.rate)),
            byte_range,
            payload_range,
            gop_index: 0,
            sub_units: vec![unit],
            packet_ids: parts.iter().map(|p| p.id).collect(),
            is_corrupted: false,
            is_error_propagated: false,
            summary: format!(
                "{} · {} samples at {} Hz",
                syntax.label, info.samples, info.rate
            ),
        });
        draft.frame_times.insert(id, time);
        draft.container_configs.project = Some(|configs, id| {
            Some(crate::ingest::RecordMetadata::epoch(
                configs.pcap.audio(id)?.epoch,
            ))
        });
        draft.container_configs.pcap.audio.insert(
            id,
            AudioRecord {
                info,
                backing,
                epoch,
            },
        );
        self.last = Some(id);
    }
}

fn note(draft: &mut IngestDraft, id: PacketId, reason: &str) {
    let summary = &mut draft.packets[id.0 as usize].summary;
    summary.push_str(" [");
    summary.push_str(reason);
    summary.push(']');
}
