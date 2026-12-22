use std::{
    collections::{BTreeMap, HashMap},
    ops::Range,
};

use iana_formats::rtp_parameters::is_dynamic_payload_type;
use rtp_formats::{packet::RtpTrivialPacket, payload_types::rtp_payload_type::MPA_AUDIO};
#[cfg(test)]
use tokio_util::bytes::Bytes;
use wire_codec::WireDecode;

use crate::{
    ByteBacking,
    errors::{AnalyzerError, AnalyzerResult},
    ingest::{
        IngestDraft,
        signaling::{find_body_start_in_slice, redacted_rtsp_message},
    },
    model::{
        CodecKind, FrameId, FrameKind, InspectTarget, MediaFrame, MediaTrack, PacketId,
        PacketRecord, SignalingEvent, SignalingId, SubUnit, SubUnitId, SubUnitKind, TrackId,
        TrackKind,
    },
    source::ByteSource,
};

mod avc;
mod mpa;

#[cfg(test)]
use avc::RtpH264AccessUnit;

/// The SSRC is local to its RTP session. Preserve the direction and TURN
/// channel so unrelated captures cannot contribute bytes to one another.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Flow<'a> {
    addresses: &'a [u8],
    ports: &'a [u8],
    protocol: u8,
    channel: Option<u16>,
}

#[derive(Default)]
struct Streams<'a> {
    media: HashMap<(Flow<'a>, u32, u8, TrackKind), RtpStreamState>,
    mpa: BTreeMap<(Flow<'a>, u32), mpa::Stream>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PcapRecords {
    audio: HashMap<FrameId, AudioRecord>,
    avc: HashMap<FrameId, avc::Record>,
}

#[derive(Debug, Clone)]
pub(crate) struct AudioRecord {
    pub(crate) info: crate::audio::FrameInfo,
    pub(crate) backing: ByteBacking,
    /// The run of uninterrupted compressed audio within this track.
    pub(crate) epoch: u64,
}

impl PcapRecords {
    fn install(draft: &mut IngestDraft) {
        draft.container_configs.project = Some(|configs, id| {
            let records = &configs.pcap;
            records
                .avc
                .get(&id)
                .map(|record| record.epoch)
                .or_else(|| records.audio(id).map(|record| record.epoch))
                .map(crate::ingest::RecordMetadata::epoch)
        });
        draft.container_configs.packet_units = Some(|configs, input| {
            let records = &configs.pcap;
            if let Some(avc) = records.avc.get(&input.frame.id) {
                return Some(avc.project(input));
            }
            let audio = records.audio(input.frame.id)?;
            let frame = input.frame;
            let Some(unit) = frame
                .sub_units
                .first()
                .and_then(|id| input.units.get(id.0 as usize))
                .filter(|unit| unit.byte_range == frame.payload_range && unit.frame_id == frame.id)
            else {
                return Some(Err(AnalyzerError::InvalidRange(
                    "Incomplete captured audio".into(),
                )));
            };
            Some(Ok(vec![crate::SourceUnit {
                unit: Some(unit.id),
                packet: None,
                target: unit.inspect_target,
                backing: audio.backing.clone(),
                before: unit.byte_range.start,
                after: unit.byte_range.end,
            }]))
        });
    }

    pub(crate) fn audio(&self, id: FrameId) -> Option<&AudioRecord> {
        self.audio.get(&id)
    }
}

#[derive(Debug, Clone)]
struct CapturedFrame {
    timestamp_us: i64,
    link_type: u32,
    link_range: Range<usize>,
}

#[derive(Debug, Default)]
struct RtpStreamState {
    track_id: TrackId,
    last_timestamp: u32,
    elapsed_ticks: i128,
    clock_hz: u32,
    last_au: Option<(u32, FrameId)>,
}

/// Ingest Classic PCAP (`µs` / `ns`, LE/BE) captures, extracting L7 media frames, packets, and signaling.
pub fn ingest_pcap(source: &ByteSource) -> AnalyzerResult<IngestDraft> {
    ingest_pcap_observed(source, &mut ())
}

pub(super) fn ingest_pcap_observed(
    source: &ByteSource,
    observer: &mut dyn crate::IndexObserver,
) -> AnalyzerResult<IngestDraft> {
    let bytes = source.as_slice();
    if bytes.len() < 24 {
        return Err(AnalyzerError::ShortHeader {
            format: "PCAP",
            needed: 24,
            available: bytes.len(),
        });
    }

    let magic = [bytes[0], bytes[1], bytes[2], bytes[3]];
    let (little_endian, is_ns) = match magic {
        [0xd4, 0xc3, 0xb2, 0xa1] => (true, false),
        [0xa1, 0xb2, 0xc3, 0xd4] => (false, false),
        [0x4d, 0x3c, 0xb2, 0xa1] => (true, true),
        [0xa1, 0xb2, 0x3c, 0x4d] => (false, true),
        _ => return Err(AnalyzerError::InvalidMagic("PCAP")),
    };

    let link_type = read_u32(&bytes[20..24], little_endian);
    let mut captured = Vec::new();
    let mut offset = 24usize;

    while offset + 16 <= bytes.len() {
        observer.checkpoint(crate::IndexPhase::Reading {
            offset,
            bytes: bytes.len(),
        })?;
        let ts_sec = read_u32(&bytes[offset..offset + 4], little_endian) as i64;
        let ts_frac = read_u32(&bytes[offset + 4..offset + 8], little_endian) as i64;
        let incl_len = read_u32(&bytes[offset + 8..offset + 12], little_endian) as usize;
        let data_start = offset + 16;
        let data_end = data_start.saturating_add(incl_len).min(bytes.len());

        let timestamp_us = if is_ns {
            ts_sec * 1_000_000 + (ts_frac / 1000)
        } else {
            ts_sec * 1_000_000 + ts_frac
        };

        if data_start < data_end {
            captured.push(CapturedFrame {
                timestamp_us,
                link_type,
                link_range: data_start..data_end,
            });
        }
        if data_start + incl_len > bytes.len() {
            break;
        }
        offset = data_start + incl_len;
    }

    process_captured_packets(source, Some(0..24), &captured, observer)
}

/// Ingest PCAPNG (`0x0A0D0D0A` Section Header, IDB, Enhanced Packet Block) captures.
pub fn ingest_pcapng(source: &ByteSource) -> AnalyzerResult<IngestDraft> {
    ingest_pcapng_observed(source, &mut ())
}

pub(super) fn ingest_pcapng_observed(
    source: &ByteSource,
    observer: &mut dyn crate::IndexObserver,
) -> AnalyzerResult<IngestDraft> {
    let bytes = source.as_slice();
    if bytes.len() < 12 {
        return Err(AnalyzerError::ShortHeader {
            format: "PCAPNG",
            needed: 12,
            available: bytes.len(),
        });
    }
    if bytes[..4] != [0x0a, 0x0d, 0x0d, 0x0a] {
        return Err(AnalyzerError::InvalidMagic("PCAPNG"));
    }

    let mut little_endian = true;
    let mut interfaces: Vec<(u32, u64)> = Vec::new(); // (link_type, ts_unit_denom)
    let mut captured = Vec::new();
    let mut offset = 0usize;

    while offset + 12 <= bytes.len() {
        observer.checkpoint(crate::IndexPhase::Reading {
            offset,
            bytes: bytes.len(),
        })?;
        let block_type_le = u32::from_le_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]);
        if block_type_le == 0x0a0d_0d0a && offset + 12 <= bytes.len() {
            // Byte-order magic at +8..+12 in SHB
            if bytes[offset + 8..offset + 12] == [0x4d, 0x3c, 0x2b, 0x1a] {
                little_endian = true;
            } else if bytes[offset + 8..offset + 12] == [0x1a, 0x2b, 0x3c, 0x4d] {
                little_endian = false;
            }
        }

        let block_type = read_u32(&bytes[offset..offset + 4], little_endian);
        let block_len = read_u32(&bytes[offset + 4..offset + 8], little_endian) as usize;
        if block_len < 12 || offset + block_len > bytes.len() {
            break;
        }

        match block_type {
            // Section Header Block resets interface list per section
            0x0a0d_0d0a => {
                interfaces.clear();
            }
            // Interface Description Block
            0x0000_0001 if block_len >= 20 => {
                let link_type = read_u16(&bytes[offset + 8..offset + 10], little_endian) as u32;
                let ts_denom =
                    parse_idb_ts_denom(&bytes[offset + 16..offset + block_len - 4], little_endian);
                interfaces.push((link_type, ts_denom));
            }
            // Enhanced Packet Block
            0x0000_0006 if block_len >= 32 => {
                let iface_id = read_u32(&bytes[offset + 8..offset + 12], little_endian) as usize;
                let ts_high = read_u32(&bytes[offset + 12..offset + 16], little_endian) as u64;
                let ts_low = read_u32(&bytes[offset + 16..offset + 20], little_endian) as u64;
                let cap_len = read_u32(&bytes[offset + 20..offset + 24], little_endian) as usize;
                let pkt_start = offset + 28;
                let pkt_end = pkt_start
                    .saturating_add(cap_len)
                    .min(offset + block_len - 4);
                let (link_type, ts_denom) =
                    interfaces.get(iface_id).copied().unwrap_or((1, 1_000_000));
                let raw_ticks = ((ts_high as u128) << 32) | (ts_low as u128);
                let timestamp_us = ((raw_ticks * 1_000_000) / (ts_denom as u128).max(1)) as i64;
                if pkt_start < pkt_end {
                    captured.push(CapturedFrame {
                        timestamp_us,
                        link_type,
                        link_range: pkt_start..pkt_end,
                    });
                }
            }
            _ => {}
        }

        offset += block_len;
    }

    process_captured_packets(source, None, &captured, observer)
}

fn parse_idb_ts_denom(opts: &[u8], little_endian: bool) -> u64 {
    let mut pos = 0usize;
    while pos + 4 <= opts.len() {
        let code = read_u16(&opts[pos..pos + 2], little_endian);
        let len = read_u16(&opts[pos + 2..pos + 4], little_endian) as usize;
        pos += 4;
        if code == 0 {
            break;
        }
        if code == 9 && len >= 1 && pos < opts.len() {
            let v = opts[pos];
            if (v & 0x80) == 0 {
                return 10u64.saturating_pow((v & 0x7f) as u32).max(1);
            }
            return 2u64.saturating_pow((v & 0x7f) as u32).max(1);
        }
        let padded = (len + 3) & !3;
        pos = pos.saturating_add(padded);
    }
    1_000_000
}

fn process_captured_packets(
    source: &ByteSource,
    header_range: Option<Range<usize>>,
    captured: &[CapturedFrame],
    observer: &mut dyn crate::IndexObserver,
) -> AnalyzerResult<IngestDraft> {
    let bytes = source.as_slice();
    let mut draft = IngestDraft {
        container_header_range: header_range,
        ..Default::default()
    };

    let mut sig_track_idx: Option<usize> = None;
    let mut rtp_streams = Streams::default();
    let base_ts_us = captured.first().map(|c| c.timestamp_us).unwrap_or(0);

    for (i, cap) in captured.iter().enumerate() {
        if i.is_multiple_of(128) {
            observer.checkpoint(crate::IndexPhase::Packets {
                processed: i,
                count: captured.len(),
            })?;
        }
        let rel_us = cap.timestamp_us.saturating_sub(base_ts_us);
        let rel_ms = rel_us / 1000;
        let Some((flow, l7_range)) =
            unwrap_l7_payload_range(bytes, cap.link_type, cap.link_range.clone())
        else {
            continue;
        };
        if l7_range.is_empty() {
            continue;
        }

        let payload = &bytes[l7_range.clone()];

        // 1. STUN Message
        if is_stun_packet(payload) {
            let track_id = ensure_sig_track(&mut draft.tracks, &mut sig_track_idx);
            let frame_id = FrameId(draft.frames.len() as u32);
            let pkt_id = PacketId(draft.packets.len() as u32);
            let sig_id = SignalingId(draft.signaling.len() as u32);
            let sub_id = SubUnitId(draft.sub_units.len() as u32);
            let msg_type = u16::from_be_bytes([payload[0], payload[1]]);
            let summary = format!("STUN msg 0x{msg_type:04x} ({}B)", payload.len());

            draft.sub_units.push(SubUnit {
                id: sub_id,
                frame_id,
                kind: crate::units::STUN_MESSAGE,
                label: summary.clone(),
                byte_range: l7_range.clone(),
                inspect_target: crate::targets::STUN_MESSAGE,
            });
            draft.packets.push(PacketRecord {
                id: pkt_id,
                index: draft.packets.len(),
                arrival_us: rel_us,
                protocol: "STUN".to_owned(),
                seq: None,
                byte_range: l7_range.clone(),
                frame_id: Some(frame_id),
                extra_frame_ids: Vec::new(),
                inspect_target: crate::targets::STUN_MESSAGE,
                summary: summary.clone(),
            });
            draft.signaling.push(SignalingEvent {
                id: sig_id,
                index: draft.signaling.len(),
                timestamp_us: rel_us,
                direction: "UDP".to_owned(),
                protocol: "STUN".to_owned(),
                summary: summary.clone(),
                byte_range: l7_range.clone(),
                frame_id: Some(frame_id),
                inspect_target: crate::targets::STUN_MESSAGE,
                evidence: analyzer_core::SignalingEvidence::Metadata,
            });
            draft.frames.push(MediaFrame {
                id: frame_id,
                track_id,
                index: draft.frames.len(),
                kind: FrameKind::Signaling,
                codec: CodecKind::Unknown("STUN".to_owned()),
                dts_ms: rel_ms,
                pts_ms: rel_ms,
                cts_ms: 0,
                duration_ms: None,
                byte_range: l7_range.clone(),
                payload_range: l7_range,
                gop_index: 0,
                sub_units: vec![sub_id],
                packet_ids: vec![pkt_id],
                is_corrupted: false,
                is_error_propagated: false,
                summary,
            });
            continue;
        }

        // 2. TURN ChannelData (0x4000..=0x4FFF): record outer ChannelData, plus unwrap inner RTP/RTCP if applicable
        if is_turn_channel_data(payload) {
            let ch_len = u16::from_be_bytes([payload[2], payload[3]]) as usize;
            let outer_end = (l7_range.start + 4 + ch_len).min(l7_range.end);
            let outer_range = l7_range.start..outer_end;
            let inner_range = (l7_range.start + 4)..outer_end;

            let pkt_id = PacketId(draft.packets.len() as u32);
            let ch_num = u16::from_be_bytes([payload[0], payload[1]]);
            draft.packets.push(PacketRecord {
                id: pkt_id,
                index: draft.packets.len(),
                arrival_us: rel_us,
                protocol: "TURN".to_owned(),
                seq: None,
                byte_range: outer_range,
                frame_id: None,
                extra_frame_ids: Vec::new(),
                inspect_target: crate::targets::TURN_CHANNEL_DATA,
                summary: format!("TURN ChannelData 0x{ch_num:04x} ({ch_len}B)"),
            });

            if !inner_range.is_empty() {
                classify_media_or_rtsp_payload(
                    source,
                    Flow {
                        channel: Some(ch_num),
                        ..flow
                    },
                    inner_range,
                    rel_us,
                    rel_ms,
                    &mut draft,
                    &mut sig_track_idx,
                    &mut rtp_streams,
                );
            }
            continue;
        }

        classify_media_or_rtsp_payload(
            source,
            flow,
            l7_range,
            rel_us,
            rel_ms,
            &mut draft,
            &mut sig_track_idx,
            &mut rtp_streams,
        );
    }

    for (i, stream) in rtp_streams.mpa.into_values().enumerate() {
        if i.is_multiple_of(128) {
            observer.checkpoint(crate::IndexPhase::Packets {
                processed: captured.len(),
                count: captured.len(),
            })?;
        }
        stream.finish(&mut draft);
    }
    avc::index(source, &mut draft, observer)?;
    Ok(draft)
}

#[allow(clippy::too_many_arguments)]
fn classify_media_or_rtsp_payload<'a>(
    source: &ByteSource,
    flow: Flow<'a>,
    l7_range: Range<usize>,
    rel_us: i64,
    rel_ms: i64,
    draft: &mut IngestDraft,
    sig_track_idx: &mut Option<usize>,
    rtp_streams: &mut Streams<'a>,
) {
    let payload = &source.as_slice()[l7_range.clone()];

    // RTCP Compound Packet (version=2, PT in 200..=209)
    if payload.len() >= 8 && (payload[0] >> 6) == 2 && (200..=209).contains(&payload[1]) {
        let track_id = ensure_sig_track(&mut draft.tracks, sig_track_idx);
        let frame_id = FrameId(draft.frames.len() as u32);
        let pkt_id = PacketId(draft.packets.len() as u32);
        let sig_id = SignalingId(draft.signaling.len() as u32);
        let sub_id = SubUnitId(draft.sub_units.len() as u32);
        let pt = payload[1];
        let summary = format!("RTCP PT={pt} ({}B)", payload.len());

        draft.sub_units.push(SubUnit {
            id: sub_id,
            frame_id,
            kind: crate::units::RTCP_COMPOUND,
            label: summary.clone(),
            byte_range: l7_range.clone(),
            inspect_target: crate::targets::RTCP_COMPOUND,
        });
        draft.packets.push(PacketRecord {
            id: pkt_id,
            index: draft.packets.len(),
            arrival_us: rel_us,
            protocol: "RTCP".to_owned(),
            seq: None,
            byte_range: l7_range.clone(),
            frame_id: Some(frame_id),
            extra_frame_ids: Vec::new(),
            inspect_target: crate::targets::RTCP_COMPOUND,
            summary: summary.clone(),
        });
        draft.signaling.push(SignalingEvent {
            id: sig_id,
            index: draft.signaling.len(),
            timestamp_us: rel_us,
            direction: "RTCP".to_owned(),
            protocol: "RTCP".to_owned(),
            summary: summary.clone(),
            byte_range: l7_range.clone(),
            frame_id: Some(frame_id),
            inspect_target: crate::targets::RTCP_COMPOUND,
            evidence: analyzer_core::SignalingEvidence::Metadata,
        });
        draft.frames.push(MediaFrame {
            id: frame_id,
            track_id,
            index: draft.frames.len(),
            kind: FrameKind::Signaling,
            codec: CodecKind::Unknown("RTCP".to_owned()),
            dts_ms: rel_ms,
            pts_ms: rel_ms,
            cts_ms: 0,
            duration_ms: None,
            byte_range: l7_range.clone(),
            payload_range: l7_range,
            gop_index: 0,
            sub_units: vec![sub_id],
            packet_ids: vec![pkt_id],
            is_corrupted: false,
            is_error_propagated: false,
            summary,
        });
        return;
    }

    // RTP Media Packet (version=2, len >= 12)
    if payload.len() >= 12
        && (payload[0] >> 6) == 2
        && let Ok(pkt_slice) = source.slice_bytes(l7_range.clone())
        && let Ok(packet) = RtpTrivialPacket::decode_exact(pkt_slice)
    {
        let rtp_hdr = &packet.header;
        let hdr_len = rtp_hdr.encoded_len();
        if hdr_len <= payload.len() {
            let rtp_body = packet.payload.as_ref();
            let body_end = l7_range.start + hdr_len + rtp_body.len();
            let ssrc = rtp_hdr.ssrc;
            let pt = rtp_hdr.payload_type();
            let seq = rtp_hdr.sequence_number;
            let ts = rtp_hdr.timestamp;

            if pt == MPA_AUDIO {
                rtp_streams
                    .mpa
                    .entry((flow, ssrc))
                    .or_insert_with(|| mpa::Stream::new(draft, ssrc))
                    .push(draft, packet, l7_range, rel_us);
                return;
            }

            let (is_audio, codec, pkt_inspect_target) = classify_rtp_media(pt, rtp_body);

            let tracks_len = draft.tracks.len() as u32;
            let unbound = is_dynamic_payload_type(pt) && codec.id().is_none();
            // An unclassified packet cannot set the timebase or become
            // the first fragment of a later video access unit.
            let (kind, clock_hz) = if is_audio {
                (TrackKind::Audio, 8_000)
            } else if unbound {
                (TrackKind::Unknown, 0)
            } else {
                (TrackKind::Video, 90_000)
            };
            let state = rtp_streams
                .media
                .entry((flow, ssrc, pt, kind))
                .or_insert_with(|| {
                    let tid = TrackId(tracks_len);
                    let label = if is_audio {
                        format!("RTP Audio SSRC 0x{ssrc:08x}")
                    } else if unbound {
                        format!("RTP PT={pt} SSRC 0x{ssrc:08x}")
                    } else {
                        format!("RTP Video SSRC 0x{ssrc:08x}")
                    };
                    draft.tracks.push(MediaTrack {
                        id: tid,
                        kind,
                        codec: codec.clone(),
                        label,
                        timescale: clock_hz,
                        decoder_config: None,
                        width: None,
                        height: None,
                        sample_rate: is_audio.then_some(clock_hz),
                        channels: is_audio.then_some(1),
                        source_track_id: None,
                        init_packet: None,
                        container_info: None,
                    });
                    RtpStreamState {
                        track_id: tid,
                        last_timestamp: ts,
                        elapsed_ticks: 0,
                        clock_hz,
                        last_au: None,
                    }
                });

            // Signed differences also keep late timestamps near the clock origin.
            state.elapsed_ticks += i128::from(ts.wrapping_sub(state.last_timestamp) as i32);
            state.last_timestamp = ts;
            let time = if unbound {
                crate::FrameTime {
                    domain: crate::ClockDomain::ArrivalMicros,
                    ticks: rel_us.max(0) as u64,
                    elapsed_ticks: rel_us.into(),
                    numerator: 1,
                    denominator: 1_000_000,
                }
            } else {
                crate::FrameTime {
                    domain: crate::ClockDomain::RtpClock {
                        clock_rate: state.clock_hz,
                    },
                    ticks: ts.into(),
                    elapsed_ticks: state.elapsed_ticks,
                    numerator: 1,
                    denominator: state.clock_hz,
                }
            };
            let rtp_pts_ms = time.micros() / 1000;

            let pkt_id = PacketId(draft.packets.len() as u32);
            let inferred = if unbound {
                " [no SDP payload mapping, showing packet arrival time]"
            } else if is_dynamic_payload_type(pt) {
                " [inferred H.264, no SDP payload mapping]"
            } else {
                ""
            };
            let pkt_summary = format!(
                "RTP PT={pt} seq={seq} ts={ts}{}{inferred}",
                if rtp_hdr.marker { " [M]" } else { "" }
            );

            // Reassemble packets at the same timestamp within this stream.
            let frame_id = match state.last_au {
                Some((prev_ts, existing_fid)) if !unbound && prev_ts == ts => {
                    let frame = &mut draft.frames[existing_fid.0 as usize];
                    frame.byte_range.end = l7_range.end;
                    frame.payload_range.end = body_end;
                    frame.packet_ids.push(pkt_id);
                    let sub_id = SubUnitId(draft.sub_units.len() as u32);
                    draft.sub_units.push(SubUnit {
                        id: sub_id,
                        frame_id: existing_fid,
                        kind: SubUnitKind::Packet {
                            schema: crate::units::RTP_PACKET,
                            seq,
                            pt,
                        },
                        label: pkt_summary.clone(),
                        byte_range: l7_range.clone(),
                        inspect_target: pkt_inspect_target,
                    });
                    frame.sub_units.push(sub_id);
                    frame.summary = format!(
                        "{} AU ({} RTP pkts){inferred}",
                        frame.codec.short_name(),
                        frame.packet_ids.len()
                    );
                    existing_fid
                }
                _ => {
                    let fid = FrameId(draft.frames.len() as u32);
                    let kind = if unbound {
                        FrameKind::Unit
                    } else if is_audio {
                        FrameKind::Audio
                    } else {
                        // Only the complete AU can prove random access.
                        FrameKind::VideoDelta
                    };
                    let sub_id = SubUnitId(draft.sub_units.len() as u32);
                    draft.sub_units.push(SubUnit {
                        id: sub_id,
                        frame_id: fid,
                        kind: SubUnitKind::Packet {
                            schema: crate::units::RTP_PACKET,
                            seq,
                            pt,
                        },
                        label: pkt_summary.clone(),
                        byte_range: l7_range.clone(),
                        inspect_target: pkt_inspect_target,
                    });
                    draft.frames.push(MediaFrame {
                        id: fid,
                        track_id: state.track_id,
                        index: draft.frames.len(),
                        kind,
                        codec,
                        dts_ms: rtp_pts_ms,
                        pts_ms: rtp_pts_ms,
                        cts_ms: 0,
                        duration_ms: None,
                        byte_range: l7_range.clone(),
                        payload_range: (l7_range.start + hdr_len)..body_end,
                        gop_index: 0,
                        sub_units: vec![sub_id],
                        packet_ids: vec![pkt_id],
                        is_corrupted: false,
                        is_error_propagated: false,
                        summary: format!("RTP seq={seq} PT={pt}{inferred}"),
                    });
                    draft.frame_times.insert(fid, time);
                    state.last_au = Some((ts, fid));
                    fid
                }
            };

            draft.packets.push(PacketRecord {
                id: pkt_id,
                index: draft.packets.len(),
                arrival_us: rel_us,
                protocol: format!("RTP({ssrc:08x})"),
                seq: Some(seq as u32),
                byte_range: l7_range,
                frame_id: Some(frame_id),
                extra_frame_ids: Vec::new(),
                inspect_target: pkt_inspect_target,
                summary: pkt_summary,
            });
            return;
        }
    }

    // RTSP over TCP
    if let Ok(text) = std::str::from_utf8(payload)
        && (text.starts_with("RTSP/1.0")
            || text.starts_with("OPTIONS ")
            || text.starts_with("DESCRIBE ")
            || text.starts_with("SETUP ")
            || text.starts_with("PLAY ")
            || text.starts_with("ANNOUNCE "))
    {
        let target = if text.starts_with("RTSP/1.0") {
            crate::targets::RTSP_RESPONSE
        } else {
            crate::targets::RTSP_REQUEST
        };
        let track_id = ensure_sig_track(&mut draft.tracks, sig_track_idx);
        let frame_id = FrameId(draft.frames.len() as u32);
        let pkt_id = PacketId(draft.packets.len() as u32);
        let sig_id = SignalingId(draft.signaling.len() as u32);
        let summary = redacted_rtsp_message(payload)
            .map(|(summary, _)| summary)
            .unwrap_or_else(|| "RTSP control".into());
        let mut sub_units = Vec::new();
        let sub_id = SubUnitId(draft.sub_units.len() as u32);
        draft.sub_units.push(SubUnit {
            id: sub_id,
            frame_id,
            kind: crate::units::RTSP_MESSAGE,
            label: summary.clone(),
            byte_range: l7_range.clone(),
            inspect_target: target,
        });
        sub_units.push(sub_id);

        if text.contains("v=0")
            && let Some(sep) = find_body_start_in_slice(payload)
        {
            let sdp_id = SubUnitId(draft.sub_units.len() as u32);
            draft.sub_units.push(SubUnit {
                id: sdp_id,
                frame_id,
                kind: crate::units::SDP_SESSION,
                label: "Embedded SDP".to_owned(),
                byte_range: (l7_range.start + sep)..l7_range.end,
                inspect_target: crate::targets::SDP_SESSION,
            });
            sub_units.push(sdp_id);
        }

        draft.packets.push(PacketRecord {
            id: pkt_id,
            index: draft.packets.len(),
            arrival_us: rel_us,
            protocol: "RTSP".to_owned(),
            seq: None,
            byte_range: l7_range.clone(),
            frame_id: Some(frame_id),
            extra_frame_ids: Vec::new(),
            inspect_target: target,
            summary: summary.clone(),
        });
        draft.signaling.push(SignalingEvent {
            id: sig_id,
            index: draft.signaling.len(),
            timestamp_us: rel_us,
            direction: "TCP".to_owned(),
            protocol: "RTSP".to_owned(),
            summary: summary.clone(),
            byte_range: l7_range.clone(),
            frame_id: Some(frame_id),
            inspect_target: target,
            evidence: analyzer_core::SignalingEvidence::Metadata,
        });
        draft.frames.push(MediaFrame {
            id: frame_id,
            track_id,
            index: draft.frames.len(),
            kind: FrameKind::Signaling,
            codec: CodecKind::Unknown("RTSP".to_owned()),
            dts_ms: rel_ms,
            pts_ms: rel_ms,
            cts_ms: 0,
            duration_ms: None,
            byte_range: l7_range.clone(),
            payload_range: l7_range,
            gop_index: 0,
            sub_units,
            packet_ids: vec![pkt_id],
            is_corrupted: false,
            is_error_propagated: false,
            summary,
        });
        return;
    }

    // Fallback: record unparsed L4 payload as PacketRecord for complete trace visibility
    let pkt_id = PacketId(draft.packets.len() as u32);
    draft.packets.push(PacketRecord {
        id: pkt_id,
        index: draft.packets.len(),
        arrival_us: rel_us,
        protocol: "RAW-L7".to_owned(),
        seq: None,
        byte_range: l7_range.clone(),
        frame_id: None,
        extra_frame_ids: Vec::new(),
        inspect_target: InspectTarget::RawBytes,
        summary: format!("Opaque L7 payload ({}B)", l7_range.len()),
    });
}

fn ensure_sig_track(tracks: &mut Vec<MediaTrack>, slot: &mut Option<usize>) -> TrackId {
    if let Some(idx) = *slot {
        return tracks[idx].id;
    }
    let idx = tracks.len();
    let id = TrackId(idx as u32);
    tracks.push(MediaTrack {
        id,
        kind: TrackKind::Signaling,
        codec: CodecKind::Unknown("CTRL".to_owned()),
        label: "Control & Signaling".to_owned(),
        timescale: 1000,
        decoder_config: None,
        width: None,
        height: None,
        sample_rate: None,
        channels: None,
        source_track_id: None,
        init_packet: None,
        container_info: None,
    });
    *slot = Some(idx);
    id
}

fn classify_rtp_media(pt: u8, rtp_body: &[u8]) -> (bool, CodecKind, InspectTarget) {
    // Embedded SDP is an inspectable signaling record. It has no transport
    // binding here, so a dynamic PT alone cannot identify an audio codec.
    if matches!(pt, 0 | 8) {
        let name = if pt == 0 { "PCMU" } else { "PCMA" };
        return (
            true,
            CodecKind::Unknown(name.into()),
            crate::targets::RTP_PACKET,
        );
    }

    if let Some(&b0) = rtp_body.first() {
        let nal_type = b0 & 0x1f;
        if (b0 & 0x80) == 0 && (matches!(nal_type, 1..=12 | 24 | 28)) {
            return (false, crate::codecs::AVC, crate::targets::RTP_H264_PACKET);
        }
    }

    (
        false,
        CodecKind::Unknown(format!("PT-{pt}")),
        crate::targets::RTP_PACKET,
    )
}

fn is_stun_packet(payload: &[u8]) -> bool {
    payload.len() >= 20 && (payload[0] & 0xc0) == 0 && payload[4..8] == [0x21, 0x12, 0xa4, 0x42]
}

fn is_turn_channel_data(payload: &[u8]) -> bool {
    if payload.len() < 4 || !(0x40..=0x7f).contains(&payload[0]) {
        return false;
    }
    let ch_len = u16::from_be_bytes([payload[2], payload[3]]) as usize;
    4 + ch_len <= payload.len()
}

fn unwrap_l7_payload_range(
    bytes: &[u8],
    link_type: u32,
    pkt_range: Range<usize>,
) -> Option<(Flow<'_>, Range<usize>)> {
    let mut pos = pkt_range.start;
    let end = pkt_range.end.min(bytes.len());
    if pos >= end {
        return None;
    }

    // L2 -> ethertype
    let ethertype: u16 = match link_type {
        // LINKTYPE_ETHERNET (1)
        1 => {
            if pos + 14 > end {
                return None;
            }
            let mut et = u16::from_be_bytes([bytes[pos + 12], bytes[pos + 13]]);
            pos += 14;
            if et == 0x8100 || et == 0x88a8 {
                if pos + 4 > end {
                    return None;
                }
                et = u16::from_be_bytes([bytes[pos + 2], bytes[pos + 3]]);
                pos += 4;
            }
            et
        }
        // LINKTYPE_NULL (0): 4-byte AF header (2 = IPv4, 24/30 = IPv6)
        0 => {
            if pos + 4 > end {
                return None;
            }
            pos += 4;
            match bytes.get(pos).map(|b| b >> 4) {
                Some(4) => 0x0800,
                Some(6) => 0x86dd,
                _ => return None,
            }
        }
        // LINKTYPE_RAW (101)
        101 => match bytes[pos] >> 4 {
            4 => 0x0800,
            6 => 0x86dd,
            _ => return None,
        },
        // LINKTYPE_LINUX_SLL (113)
        113 => {
            if pos + 16 > end {
                return None;
            }
            let et = u16::from_be_bytes([bytes[pos + 14], bytes[pos + 15]]);
            pos += 16;
            et
        }
        _ => return None,
    };

    // L3 (IPv4 or IPv6) -> L4 protocol + trimmed payload end
    let (addresses, proto, l3_end) = match ethertype {
        0x0800 => {
            if pos + 20 > end {
                return None;
            }
            let ihl = ((bytes[pos] & 0x0f) as usize) * 4;
            if ihl < 20 || pos + ihl > end {
                return None;
            }
            let total_len = u16::from_be_bytes([bytes[pos + 2], bytes[pos + 3]]) as usize;
            let ip_end = if total_len >= ihl && pos + total_len <= end {
                pos + total_len
            } else {
                end
            };
            let proto = bytes[pos + 9];
            let addresses = &bytes[pos + 12..pos + 20];
            pos += ihl;
            (addresses, proto, ip_end)
        }
        0x86dd => {
            if pos + 40 > end {
                return None;
            }
            let plen = u16::from_be_bytes([bytes[pos + 4], bytes[pos + 5]]) as usize;
            let proto = bytes[pos + 6];
            let addresses = &bytes[pos + 8..pos + 40];
            pos += 40;
            let ip_end = if pos + plen <= end { pos + plen } else { end };
            (addresses, proto, ip_end)
        }
        _ => return None,
    };

    // L4 (UDP=17, TCP=6)
    let range = match proto {
        17 => {
            if pos + 8 > l3_end {
                return None;
            }
            let udp_len = u16::from_be_bytes([bytes[pos + 4], bytes[pos + 5]]) as usize;
            let payload_start = pos + 8;
            let payload_end = if udp_len >= 8 && pos + udp_len <= l3_end {
                pos + udp_len
            } else {
                l3_end
            };
            (payload_start <= payload_end).then_some(payload_start..payload_end)
        }
        6 => {
            if pos + 20 > l3_end {
                return None;
            }
            let data_off = ((bytes[pos + 12] >> 4) as usize) * 4;
            if data_off < 20 || pos + data_off > l3_end {
                return None;
            }
            Some((pos + data_off)..l3_end)
        }
        _ => None,
    }?;
    Some((
        Flow {
            addresses,
            ports: &bytes[pos..pos + 4],
            protocol: proto,
            channel: None,
        },
        range,
    ))
}

#[inline]
fn read_u16(b: &[u8], little_endian: bool) -> u16 {
    if little_endian {
        u16::from_le_bytes([b[0], b[1]])
    } else {
        u16::from_be_bytes([b[0], b[1]])
    }
}

#[inline]
fn read_u32(b: &[u8], little_endian: bool) -> u32 {
    if little_endian {
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    } else {
        u32::from_be_bytes([b[0], b[1], b[2], b[3]])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(seq: u16, data: &[u8]) -> Bytes {
        // One CSRC, four extension bytes, two padding bytes.
        let mut raw = vec![0xb1, 96];
        raw.extend_from_slice(&seq.to_be_bytes());
        raw.extend_from_slice(&[0; 12]);
        raw.extend_from_slice(&[0xbe, 0xde, 0, 1, 0x10, 0xaa, 0, 0]);
        raw.extend_from_slice(data);
        raw.extend_from_slice(&[0, 2]);
        raw.into()
    }

    #[test]
    fn captured_rtsp_does_not_duplicate_the_request_target_or_reason_phrase() {
        for (raw, expected) in [
            (
                "PLAY rtsp://host/PRIVATE RTSP/1.0\r\nCSeq: 2\r\n\r\n",
                "PLAY (CSeq=2)",
            ),
            (
                "RTSP/1.0 401 PRIVATE\r\nCSeq: 2\r\n\r\n",
                "RTSP 401 (CSeq=2)",
            ),
            ("OPTIONS PRIVATE", "RTSP control"),
        ] {
            let source = ByteSource::from_bytes("capture", Bytes::from_static(raw.as_bytes()));
            let mut draft = IngestDraft::default();
            classify_media_or_rtsp_payload(
                &source,
                Flow::default(),
                0..source.len(),
                0,
                0,
                &mut draft,
                &mut None,
                &mut Streams::default(),
            );
            assert_eq!(draft.signaling[0].summary, expected);
            assert_eq!(draft.frames[0].summary, expected);
            assert_eq!(draft.packets[0].summary, expected);
            assert_eq!(draft.sub_units[0].label, expected);
            assert_eq!(
                source.slice(draft.signaling[0].byte_range.clone()).unwrap(),
                raw.as_bytes()
            );
            assert!(!format!("{draft:?}").contains("PRIVATE"));
        }
    }

    #[test]
    fn static_g711_and_unbound_dynamic_payloads_have_separate_clocks() {
        let mut draft = IngestDraft::default();
        let mut streams = Streams::default();
        let mut sig = None;
        let mut start = 0;
        for (i, (pt, codec, step)) in [
            (111, CodecKind::Unknown("PT-111".into()), 960u32),
            (0, CodecKind::Unknown("PCMU".into()), 160),
            (8, CodecKind::Unknown("PCMA".into()), 160),
        ]
        .into_iter()
        .enumerate()
        {
            // Reuse the SSRC and the previous payload's last timestamp.
            for seq in [0u8, 1] {
                let mut raw = vec![0x80, pt, 0, (2 * i) as u8 + seq];
                raw.extend_from_slice(&(start + u32::from(seq) * step).to_be_bytes());
                raw.extend_from_slice(&[0, 0, 0, 1, 0xf8, 0xff, 0xfe]);
                let source = ByteSource::from_bytes("rtp", raw.into());
                classify_media_or_rtsp_payload(
                    &source,
                    Flow::default(),
                    0..source.len(),
                    i64::from(seq) * 41_000,
                    i64::from(seq) * 41,
                    &mut draft,
                    &mut sig,
                    &mut streams,
                );
            }
            start += step;
            assert_eq!(draft.tracks[i].codec, codec);
            let frame = &draft.frames[2 * i + 1];
            assert_eq!(frame.codec, codec);
            assert_eq!(frame.pts_ms, if pt == 111 { 41 } else { 20 });
            assert_eq!(frame.summary.contains("no SDP payload mapping"), pt == 111);
            if pt == 111 {
                assert_eq!(frame.kind, FrameKind::Unit);
                assert_eq!(draft.tracks[i].kind, TrackKind::Unknown);
                assert_eq!(draft.tracks[i].sample_rate, None);
                assert_eq!(
                    draft.frame_times[&frame.id].domain,
                    crate::ClockDomain::ArrivalMicros
                );
            }
        }
    }

    #[test]
    fn unknown_dynamic_payload_cannot_prime_a_video_clock_or_join_an_access_unit() {
        let mut draft = IngestDraft::default();
        let mut streams = Streams::default();
        let packets = [(1, 0u32, 0xf8), (2, 0, 0x65), (3, 9000, 0x41)].map(|(seq, ts, byte)| {
            let mut raw = packet(seq, &[byte, 0x80]).to_vec();
            raw[4..8].copy_from_slice(&ts.to_be_bytes());
            raw
        });
        let source = ByteSource::from_bytes("rtp", packets.concat().into());
        let mut offset = 0;
        for packet in packets {
            let range = offset..offset + packet.len();
            offset = range.end;
            classify_media_or_rtsp_payload(
                &source,
                Flow::default(),
                range,
                0,
                0,
                &mut draft,
                &mut None,
                &mut streams,
            );
        }
        avc::index(&source, &mut draft, &mut ()).unwrap();
        assert_eq!(draft.frames.len(), 3);
        assert_eq!(draft.frames[0].kind, FrameKind::Unit);
        assert_eq!(draft.frames[1].kind, FrameKind::VideoKey);
        assert_eq!(draft.frames[2].pts_ms, 100);
        assert_eq!(draft.frame_times[&FrameId(2)].denominator, 90_000);
    }

    fn fragmented_access_unit() -> (ByteSource, IngestDraft) {
        let packets = [
            packet(0, &[0x67, 0x42, 0, 0x1e, 0xda, 5, 7, 0xe4]),
            packet(1, &[0x68, 0xce, 0x3c, 0x80]),
            packet(2, &[0x7c, 0x85, 0x88]),
            packet(3, &[0x7c, 0x45, 0x80]),
        ];
        let source = ByteSource::from_bytes("fragments", packets.concat().into());
        let mut draft = IngestDraft::default();
        let mut offset = 0;
        let mut streams = Streams::default();
        for packet in packets {
            let range = offset..offset + packet.len();
            offset = range.end;
            classify_media_or_rtsp_payload(
                &source,
                Flow::default(),
                range,
                0,
                0,
                &mut draft,
                &mut None,
                &mut streams,
            );
        }
        avc::index(&source, &mut draft, &mut ()).unwrap();
        (source, draft)
    }

    const OTHER_FRAGMENTS: crate::InputFormat = crate::InputFormat::new(
        "test.fragments",
        &crate::FormatProfile {
            boundary: crate::RecordBoundary::Fragment,
            ..crate::FormatProfile::new("Other fragments", "FRAG")
        },
    );

    #[test]
    fn fragment_boundary_alone_does_not_install_a_packet_reader() {
        use crate::{EntityAnchor, FrameId, LayerRole, SessionBuilder, SessionOrigin};
        for format in [OTHER_FRAGMENTS, crate::formats::PCAP] {
            let (source, mut draft) = fragmented_access_unit();
            draft.container_configs = Default::default();
            let session = SessionBuilder::new(format, SessionOrigin::Recording)
                .finish(source, draft)
                .unwrap();
            let stack = session.resolve_lineage(EntityAnchor::Frame(FrameId(0)));
            assert!(stack.slots.iter().all(|s| s.role != LayerRole::CodecUnit));
            assert_eq!(crate::avc_units(&session, FrameId(0)).unwrap().count(), 0);
        }
    }

    #[test]
    fn projection_rejects_replaced_owners_and_timestamps_without_falling_back() {
        use crate::{EntityAnchor, LayerRole, SessionBuilder, SessionOrigin};
        let (source, draft) = fragmented_access_unit();
        let original = SessionBuilder::with_analyzers(
            crate::formats::PCAP,
            SessionOrigin::Recording,
            crate::TrackAnalyzers::default(),
        )
        .finish(source, draft)
        .unwrap();
        let id = FrameId(0);
        let units: Vec<_> = crate::avc_units(&original, id)
            .unwrap()
            .collect::<AnalyzerResult<_>>()
            .unwrap();
        assert_eq!(units.len(), 3);
        assert_eq!(units[2].bytes.as_ref(), &[0x65, 0x88, 0x80]);
        assert!(units.iter().all(|unit| unit.unit.is_none()));
        let stack = original.resolve_lineage(EntityAnchor::Packet(PacketId(3)));
        assert_eq!(stack.slots.len(), 2);
        assert_eq!(stack.slots[0].siblings.len(), 4);
        assert_eq!(stack.slots[1].siblings.len(), 3);
        assert_eq!(stack.slots[1].active_idx, 2);
        for mutation in 0..3 {
            let mut session = original.clone();
            match mutation {
                0 => session.packets[2].frame_id = Some(FrameId(1)),
                1 => {
                    let (source, mut wrong_timestamp) = fragmented_access_unit();
                    wrong_timestamp.frame_times.get_mut(&id).unwrap().ticks += 1;
                    session = SessionBuilder::new(crate::formats::PCAP, SessionOrigin::Recording)
                        .finish(source, wrong_timestamp)
                        .unwrap();
                }
                _ => session.frames[0].track_id = TrackId(1),
            }
            assert!(matches!(
                crate::avc_units(&session, id),
                Err(AnalyzerError::InvalidRange(_))
            ));
            let stack = session.resolve_lineage(EntityAnchor::Frame(id));
            assert!(stack.slots.iter().all(|s| s.role != LayerRole::CodecUnit));
        }
    }

    #[test]
    fn independent_fragment_reader_owns_order_and_installs_after_an_empty_prefix() {
        use crate::{EntityAnchor, SessionBuilder, SessionOrigin, SourceUnit};
        let (_, mut draft) = fragmented_access_unit();
        // This reader carries a picture before its headers in storage, but
        // presents them first in decoding order. It has no RTP packets.
        let source = ByteSource::from_bytes(
            "other",
            Bytes::from_static(&[
                0x65, 0x88, 0x80, 0x67, 0x42, 0, 0x1e, 0xda, 5, 7, 0xe4, 0x68, 0xce, 0x3c, 0x80,
            ]),
        );
        draft.container_configs = Default::default();
        draft.sub_units = Default::default();
        draft.packets = Default::default();
        draft.frame_times.clear();
        let frame = &mut draft.frames[0];
        frame.byte_range = 0..source.len();
        frame.payload_range = frame.byte_range.clone();
        frame.sub_units.clear();
        frame.packet_ids.clear();
        draft.container_configs.packet_units = Some(|_, input| {
            Some(Ok([3..11, 11..15, 0..3]
                .into_iter()
                .enumerate()
                .map(|(i, layer_range)| SourceUnit {
                    unit: None,
                    packet: None,
                    target: crate::targets::H264_NALU,
                    backing: ByteBacking::StreamSlice {
                        outer_range: input.frame.byte_range.clone(),
                        layer_range,
                    },
                    before: 10 + i,
                    after: 11 + i,
                })
                .collect()))
        });
        let mut builder = SessionBuilder::with_analyzers(
            OTHER_FRAGMENTS,
            SessionOrigin::LiveTransport,
            crate::analyzers(),
        );
        let empty = builder
            .snapshot_appended(
                ByteSource::from_bytes("other", Bytes::new()),
                &mut IngestDraft::default(),
            )
            .unwrap();
        assert!(empty.frames.is_empty());
        let session = builder.snapshot_appended(source, &mut draft).unwrap();
        let units: Vec<_> = crate::avc_units(&session, FrameId(0))
            .unwrap()
            .collect::<AnalyzerResult<_>>()
            .unwrap();
        assert_eq!(units.len(), 3);
        assert!(units[0].parameters.decoder_ebsp(0).is_none());
        assert!(units[1].parameters.decoder_ebsp(0).is_none());
        assert!(units[2].parameters.decoder_ebsp(0).is_some());
        assert_eq!(units[2].bytes.as_ref(), &[0x65, 0x88, 0x80]);
        let stack = session.resolve_lineage(EntityAnchor::Frame(FrameId(0)));
        let layer = stack.slots.last().unwrap();
        assert_eq!(layer.siblings.len(), 3);
        assert_eq!(layer.siblings[2].byte_range, 0..3);
        assert_eq!(
            crate::inspect_lineage_node(&session, &layer.siblings[2])
                .unwrap()
                .raw_bytes,
            units[2].bytes
        );
    }

    #[test]
    fn h264_mixed_packetization_preserves_source_spans_and_wraparound() {
        let mut au = RtpH264AccessUnit::default();
        for (i, raw) in [
            packet(65534, &[0x67, 1]),
            packet(65535, &[0x78, 0, 2, 0x68, 2, 0, 2, 0x06, 3]),
            packet(0, &[0x7c, 0x85, 4]),
            packet(1, &[0x7c, 0x45, 5]),
        ]
        .into_iter()
        .enumerate()
        {
            let start = 100 * i;
            au.push(start..start + raw.len(), raw).unwrap();
        }
        let units = au.finish().unwrap();
        assert_eq!(units.len(), 4);
        for (unit, range) in units.iter().zip([24..26, 127..129, 131..133]) {
            assert!(
                matches!(unit, ByteBacking::StreamSlice { layer_range, .. } if *layer_range == range)
            );
        }
        let ByteBacking::Reassembled {
            bytes,
            source_ranges,
        } = &units[3]
        else {
            panic!()
        };
        assert_eq!(bytes.as_ref(), &[0x65, 4, 5]);
        assert_eq!(source_ranges, &[224..227, 324..327]);
    }

    #[test]
    fn h264_rejects_incomplete_fragments_gaps_and_malformed_aggregation() {
        let start = packet(10, &[0x7c, 0x85, 4]);
        let end = packet(11, &[0x7c, 0x45, 5]);
        let mut incomplete = RtpH264AccessUnit::default();
        incomplete.push(0..start.len(), start.clone()).unwrap();
        assert!(incomplete.finish().is_none());
        for bad in [
            end,
            packet(10, &[0x78, 0, 4, 0x67]),
            packet(10, &[0x78, 0, 0]),
            packet(10, &[0x78]),
            packet(10, &[0x78, 0, 1, 0x78]),
            packet(10, &[0x78, 0, 1, 0xe5]),
            packet(10, &[0xfc, 0x85, 4]),
            packet(10, &[0x7c, 0xc5, 4]),
        ] {
            assert!(
                RtpH264AccessUnit::default()
                    .push(0..bad.len(), bad)
                    .is_none()
            );
        }
        for bad in [packet(12, &[0x7c, 0x45, 5]), packet(11, &[0x7c, 0x41, 5])] {
            let mut au = RtpH264AccessUnit::default();
            au.push(0..start.len(), start.clone()).unwrap();
            assert!(au.push(100..100 + bad.len(), bad).is_none());
        }
    }
}
