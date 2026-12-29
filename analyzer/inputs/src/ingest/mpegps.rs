//! Local MPEG-2 Program Stream (`.ps` / `.mpg` / `.mpeg`) ingest with `WireInspect` records
//! and exact PES payload byte ranges (`ByteBacking::Reassembled` for multi-PES video AUs).

use std::{collections::HashMap, ops::Range};

use super::mpeg::{self, MpegUnitSpec};
use codec_common::video::reader::AnnexBCodec;
use mpegps_adapter::{MpegPsRecordDemuxer, PsRecordOutput, PsVideoKind};
use mpegps_formats::{PES_START_CODE_PREFIX, PsRecord, stream_id, stream_type};
use tokio_util::bytes::Bytes;
use wire_codec::{ByteReader, WireDecode};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    AnalyzerError, ClockDomain, CodecKind, FrameTime, TrackCapabilities, TrackCapabilityReason,
    audio::DemuxedAudio,
    errors::AnalyzerResult,
    ingest::{ContainerConfigs, IngestDraft, Projection, RecordMetadata, UnitInput},
    model::{
        FrameId, FrameKind, MediaFrame, MediaTrack, PacketId, PacketRecord, SubUnitId, TrackId,
        TrackKind,
    },
    source::ByteSource,
};

pub fn looks_like_mpegps(bytes: &[u8]) -> bool {
    bytes.len() >= 14
        && bytes[..3] == PES_START_CODE_PREFIX
        && bytes[3] == stream_id::PACK_HEADER
        && (bytes[4] & 0xC0) == 0x40
}

#[derive(Debug, Clone)]
pub(crate) struct PsFrameRecord {
    dts_ns: u64,
    pub(crate) payload: Vec<Range<usize>>,
    pub(crate) units: Vec<MpegUnitSpec>,
}

impl PsFrameRecord {
    pub(crate) fn unit(&self, id: SubUnitId) -> Option<&MpegUnitSpec> {
        let offset = id.0.checked_sub(self.units.first()?.unit.0)?;
        self.units
            .get(offset as usize)
            .filter(|spec| spec.unit == id)
    }
}

pub(crate) fn project_units(configs: &ContainerConfigs, input: UnitInput<'_>) -> Projection {
    let record = configs.mpegps.get(&input.frame.id)?;
    mpeg::project(&record.units, input)
}

struct PesSpan {
    stream_id: u8,
    packet_id: PacketId,
    packet_range: Range<usize>,
    payload_range: Range<usize>,
}

pub fn ingest_mpegps(source: &ByteSource) -> AnalyzerResult<IngestDraft> {
    let raw = source.as_slice();
    let mut draft = IngestDraft::default();
    draft.container_configs.packet_units = Some(project_units);
    draft.container_configs.project = Some(|configs, id| {
        let record = configs.mpegps.get(&id)?;
        Some(RecordMetadata {
            decode_us: Some((record.dts_ns / 1000) as i64),
            ..Default::default()
        })
    });

    let mut demuxer = MpegPsRecordDemuxer::default();
    let mut index = PsIndex::default();

    let mut offset = 0usize;
    while offset + 4 <= raw.len() {
        let mut reader = ByteReader::from_slice(&raw[offset..]);
        let start = offset;
        let record = PsRecord::decode(&mut reader).ctx(AnalyzerError::InvalidRecord, |e| {
            frame!("mpegps.decode_record", offset = start).with_reason(e.diagnostic())
        })?;
        let consumed = (raw.len() - offset) - reader.remaining();
        if consumed == 0 {
            break;
        }
        let end = start + consumed;
        let packet_id = PacketId(draft.packets.len() as u32);
        let summary = match &record {
            PsRecord::PackHeader(p) => format!("PS Pack Header (SCR={})", p.scr.base()),
            PsRecord::SystemHeader(_) => "PS System Header".to_owned(),
            PsRecord::ProgramStreamMap(psm) => {
                format!(
                    "PSM (v{}, {} streams)",
                    psm.psm_version,
                    psm.elementary_streams.len()
                )
            }
            PsRecord::Pes(pes) => format!("PES {:#04x} ({}B)", pes.stream_id, pes.payload.len()),
            PsRecord::ProgramEnd => "PS Program End".to_owned(),
        };
        draft.packets.push(PacketRecord {
            id: packet_id,
            index: draft.packets.len(),
            arrival_us: 0,
            protocol: "MPEG-PS".to_owned(),
            seq: None,
            byte_range: start..end,
            frame_id: None,
            extra_frame_ids: Vec::new(),
            inspect_target: crate::targets::MPEG_PS_RECORD,
            summary,
        });
        let completed = demuxer
            .push_record(&record)
            .ctx(AnalyzerError::InvalidRecord, |e| {
                frame!("mpegps.demux_record", offset = start).with_reason(e.diagnostic())
            })?;
        let current = match &record {
            PsRecord::Pes(pes) => Some((
                &pes.payload,
                PesSpan {
                    stream_id: pes.stream_id,
                    packet_id,
                    packet_range: start..end,
                    payload_range: end - pes.payload.len()..end,
                },
            )),
            _ => None,
        };
        index.append(&mut draft, source, completed, current)?;
        match record {
            PsRecord::ProgramStreamMap(map) if map.current_next_indicator => {
                index.apply_map(&mut draft, &map);
            }
            PsRecord::ProgramEnd => index = PsIndex::default(),
            _ => {}
        }
        offset = end;
    }

    let completed = demuxer
        .finish_access_unit()
        .ctx(AnalyzerError::InvalidRecord, |e| {
            frame!("mpegps.flush_eof", offset = offset).with_reason(e.diagnostic())
        })?;
    index.append(&mut draft, source, completed, None)?;
    Ok(draft)
}

#[derive(Default)]
struct PsIndex {
    video_tracks: HashMap<u8, (PsVideoKind, TrackId)>,
    audio_tracks: HashMap<u8, (TrackId, DemuxedAudio)>,
    video_pes: HashMap<u8, Vec<PesSpan>>,
}

impl PsIndex {
    fn apply_map(&mut self, draft: &mut IngestDraft, map: &mpegps_formats::ProgramStreamMap) {
        for entry in &map.elementary_streams {
            let sid = entry.elementary_stream_id;
            if (stream_id::VIDEO_MIN..=stream_id::VIDEO_MAX).contains(&sid) {
                self.video_track(draft, sid, PsVideoKind::declared(entry.stream_type));
            }
        }
    }

    fn video_track(
        &mut self,
        draft: &mut IngestDraft,
        stream_id: u8,
        video_kind: PsVideoKind,
    ) -> TrackId {
        if let Some(&(kind, id)) = self.video_tracks.get(&stream_id)
            && kind == video_kind
        {
            return id;
        }
        let (codec, reason) = match video_kind {
            PsVideoKind::Supported(AnnexBCodec::Avc) => (crate::codecs::AVC, None),
            PsVideoKind::Supported(AnnexBCodec::Hevc) => (crate::codecs::HEVC, None),
            PsVideoKind::Unsupported { stream_type } => {
                let name = match stream_type {
                    stream_type::MPEG2_VIDEO => "MPEG-2 Video".to_owned(),
                    stream_type::MPEG4_VIDEO => "MPEG-4 Visual".to_owned(),
                    _ => format!("stream_type 0x{stream_type:02X}"),
                };
                (
                    CodecKind::Unknown(name),
                    Some(TrackCapabilityReason::UnsupportedElementaryStream { stream_type }),
                )
            }
            PsVideoKind::Unidentified => (
                CodecKind::Unknown("Unknown".to_owned()),
                Some(TrackCapabilityReason::UnidentifiedElementaryStream),
            ),
        };
        let id = new_track(draft, stream_id, TrackKind::Video, codec);
        if let Some(reason) = reason {
            draft.container_configs.mpeg_tracks.insert(
                id,
                TrackCapabilities {
                    discovered: true,
                    demux_supported: false,
                    indexed: false,
                    syntax_inspectable: false,
                    preview_compatible: false,
                    reason: Some(reason),
                },
            );
        }
        self.video_tracks.insert(stream_id, (video_kind, id));
        id
    }

    fn append(
        &mut self,
        draft: &mut IngestDraft,
        source: &ByteSource,
        output: PsRecordOutput,
        current: Option<(&Bytes, PesSpan)>,
    ) -> AnalyzerResult<()> {
        // Complete under the old generation before installing map changes.
        for unit in output.video {
            let spans = self.video_pes.remove(&unit.stream_id).ok_or_else(|| {
                AnalyzerError::InvalidRange("MPEG-PS video without source packets".to_owned())
            })?;
            let id = self.video_track(draft, unit.stream_id, unit.kind);
            append_frames(draft, id, unit.frames, FrameSource::Video(&spans, source))?;
        }
        for sid in output.invalidated {
            self.video_tracks.remove(&sid);
            self.audio_tracks.remove(&sid);
        }
        if let Some(first) = output.audio.first() {
            let (payload, pes) = current.as_ref().ok_or_else(|| {
                AnalyzerError::InvalidRange("MPEG-PS audio emitted without a PES packet".to_owned())
            })?;
            let codec = match first {
                media_core::MediaFrame::AudioConfig { config, .. } => {
                    crate::audio::identify(config.as_ref().into())
                }
                media_core::MediaFrame::Audio { frame_info, .. } => {
                    crate::audio::identify(frame_info.codec_id)
                }
                _ => {
                    return Err(AnalyzerError::InvalidRange(
                        "MPEG-PS video emitted without an access unit".to_owned(),
                    ));
                }
            };
            let sid = pes.stream_id;
            if self
                .audio_tracks
                .get(&sid)
                .is_some_and(|(id, _)| draft.tracks[id.0 as usize].codec != codec)
            {
                self.audio_tracks.remove(&sid);
            }
            let (id, state) = self.audio_tracks.entry(sid).or_insert_with(|| {
                (
                    new_track(draft, sid, TrackKind::Audio, codec),
                    DemuxedAudio::default(),
                )
            });
            append_frames(
                draft,
                *id,
                output.audio,
                FrameSource::Audio {
                    pes,
                    payload,
                    state,
                },
            )?;
        }
        if let Some((payload, pes)) = current
            && !payload.is_empty()
            && (stream_id::VIDEO_MIN..=stream_id::VIDEO_MAX).contains(&pes.stream_id)
        {
            self.video_pes.entry(pes.stream_id).or_default().push(pes);
        }
        Ok(())
    }
}

fn new_track(draft: &mut IngestDraft, sid: u8, kind: TrackKind, codec: CodecKind) -> TrackId {
    let id = TrackId(draft.tracks.len() as u32);
    draft.tracks.push(MediaTrack {
        id,
        kind,
        label: format!(
            "MPEG-PS {kind:?} ({}, stream 0x{sid:02X})",
            codec.short_name()
        ),
        codec,
        timescale: mpegps_formats::TIMESCALE as u32,
        decoder_config: None,
        width: None,
        height: None,
        sample_rate: None,
        channels: None,
        source_track_id: Some(u32::from(sid)),
        init_packet: None,
        container_info: None,
    });
    id
}

enum FrameSource<'a> {
    Video(&'a [PesSpan], &'a ByteSource),
    Audio {
        pes: &'a PesSpan,
        payload: &'a [u8],
        state: &'a mut DemuxedAudio,
    },
}

/// Locate each NAL in the ordered payload fragments, excluding interleaved PES
/// packets. The Annex B indexer visits ranges in ascending byte order.
fn video_locator(
    spans: &[PesSpan],
) -> impl FnMut(Range<usize>) -> (Option<PacketId>, Vec<Range<usize>>) + '_ {
    let mut cursor = spans.iter().peekable();
    let mut base = 0;
    move |range: Range<usize>| {
        let mut parts = Vec::new();
        let mut packet = None;
        while let Some(span) = cursor.peek() {
            let end = base + span.payload_range.len();
            let left = range.start.max(base);
            let right = range.end.min(end);
            if left < right {
                packet.get_or_insert(span.packet_id);
                let offset = span.payload_range.start;
                parts.push(offset + (left - base)..offset + (right - base));
            }
            if range.end < end {
                break;
            }
            base = end;
            cursor.next();
        }
        (packet, parts)
    }
}

fn append_frames(
    draft: &mut IngestDraft,
    track_id: TrackId,
    frames: Vec<media_core::MediaFrame>,
    mut source: FrameSource<'_>,
) -> AnalyzerResult<()> {
    use media_core::MediaFrame as Output;
    let pes = match &source {
        FrameSource::Video(spans, _) => *spans,
        FrameSource::Audio { pes, .. } => std::slice::from_ref(*pes),
    };
    let Some((first, last)) = pes.first().zip(pes.last()) else {
        return Err(AnalyzerError::InvalidRange(
            "MPEG-PS access unit without source packets".to_owned(),
        ));
    };
    for frame in frames {
        let frame_id = FrameId(draft.frames.len() as u32);
        let len = frame.payload_bytes_len();
        let pts_ns = frame.get_presentation_timestamp_ns();
        let dts_ns = frame.get_decode_timestamp_ns();
        let is_key = frame.is_video_key_frame();
        let codec = draft.tracks[track_id.0 as usize].codec.clone();
        let mut sub_units = Vec::new();
        let mut units = Vec::new();
        let mut duration_ms = None;
        let mut damaged = false;
        let (kind, payload_range, payload) = match (&mut source, frame) {
            (FrameSource::Video(..), Output::VideoConfig { config, .. }) => {
                if let Some((width, height)) = config.dimensions() {
                    let track = &mut draft.tracks[track_id.0 as usize];
                    track.width = Some(width);
                    track.height = Some(height);
                }
                (FrameKind::Config, 0..0, Vec::new())
            }
            (FrameSource::Video(spans, source), Output::Video { .. }) => {
                let ranges: Vec<_> = spans.iter().map(|p| p.payload_range.clone()).collect();
                let bytes = source.gather_bytes(&ranges, source.as_slice().len())?;
                mpeg::index_annex_b(
                    draft,
                    frame_id,
                    codec == crate::codecs::HEVC,
                    &bytes,
                    video_locator(spans),
                    &mut sub_units,
                    &mut units,
                )?;
                let kind = if is_key {
                    FrameKind::VideoKey
                } else {
                    FrameKind::VideoDelta
                };
                (
                    kind,
                    first.payload_range.start..last.payload_range.end,
                    ranges,
                )
            }
            (
                FrameSource::Audio { state, .. },
                Output::AudioConfig {
                    config,
                    audio_format,
                    ..
                },
            ) => {
                let rec = state.configure(draft, frame_id, audio_format, *config);
                let track = &mut draft.tracks[track_id.0 as usize];
                track.sample_rate = Some(rec.rate);
                track.channels = Some(rec.channels);
                (rec.kind, 0..0, Vec::new())
            }
            (
                FrameSource::Audio {
                    state,
                    payload: bytes,
                    ..
                },
                Output::Audio {
                    frame_info,
                    payload,
                },
            ) => {
                let local = wire_codec::subslice_byte_range(bytes, &payload).ok_or_else(|| {
                    AnalyzerError::InvalidRange("MPEG-PS audio outside its PES payload".to_owned())
                })?;
                let start = first.payload_range.start;
                let range = start + local.start..start + local.end;
                let rec = state.sample(draft, &frame_info, &payload);
                duration_ms = rec.duration_ms;
                damaged = rec.damaged;
                let track = &mut draft.tracks[track_id.0 as usize];
                track.sample_rate.get_or_insert(rec.rate);
                track.channels.get_or_insert(rec.channels);
                sub_units = rec.index_units(draft, frame_id, range.clone());
                for &id in &sub_units {
                    units.push(MpegUnitSpec {
                        unit: id,
                        packet: Some(first.packet_id),
                        target: draft.sub_units[id.0 as usize].inspect_target,
                        ranges: vec![range.clone()],
                        span: range.clone(),
                    });
                }
                (rec.kind, range.clone(), vec![range])
            }
            (_, Output::Metadata { .. }) => continue,
            _ => {
                return Err(AnalyzerError::InvalidRange(
                    "MPEG-PS media kind and source disagree".to_owned(),
                ));
            }
        };
        let byte_range = if kind == FrameKind::Config {
            0..0
        } else {
            first.packet_range.start..last.packet_range.end
        };
        draft.container_configs.mpegps.insert(
            frame_id,
            PsFrameRecord {
                dts_ns,
                payload,
                units,
            },
        );
        // Preserve the demuxer's presentation clock, including samples that
        // start part way through a PES. Milliseconds are only a display value.
        draft.frame_times.insert(
            frame_id,
            FrameTime {
                domain: ClockDomain::MediaPts {
                    timescale: 1_000_000_000,
                },
                ticks: pts_ns,
                elapsed_ticks: pts_ns.into(),
                numerator: 1,
                denominator: 1_000_000_000,
            },
        );
        draft.frames.push(MediaFrame {
            id: frame_id,
            track_id,
            index: draft.frames.len(),
            kind,
            codec,
            dts_ms: (dts_ns / 1_000_000) as i64,
            pts_ms: (pts_ns / 1_000_000) as i64,
            cts_ms: ((i128::from(pts_ns) - i128::from(dts_ns)) / 1_000_000) as i64,
            duration_ms,
            byte_range,
            payload_range,
            gop_index: 0,
            sub_units,
            packet_ids: Vec::new(),
            is_corrupted: damaged,
            is_error_propagated: false,
            summary: format!("PS {:?} ({len}B)", kind),
        });
        super::link_packets(draft, frame_id, pes.iter().map(|s| s.packet_id).collect());
    }
    Ok(())
}

/// Safe redacted summary for SIP messages omitting `Authorization` values and URI credentials.
pub fn redacted_sip_summary(raw: &str) -> String {
    match <sip_formats::SipMessage as wire_codec::TextInspect>::parse_text(raw) {
        Ok(msg) => {
            let head = match msg.start_line {
                sip_formats::SipStartLine::Request { method, .. } => {
                    format!("SIP {}", method.as_str())
                }
                sip_formats::SipStartLine::Response { status_code, .. } => {
                    format!("SIP {status_code}")
                }
            };
            match msg.cseq() {
                Ok(cseq) => format!("{head} (CSeq={})", cseq.number),
                Err(_) => head,
            }
        }
        Err(_) => "SIP (malformed)".to_owned(),
    }
}

/// Inspect a standalone `SipMessage` (redacting secret headers in summary) and attach child
/// `Gb28181Sdp` or `ManscdpMessage` syntax trees when present.
pub fn inspect_sip_bytes(slice: &Bytes) -> (Bytes, wire_codec::SyntaxTree, Option<String>) {
    use wire_codec::TextInspect;
    let Ok(text) = std::str::from_utf8(slice) else {
        return (
            slice.clone(),
            wire_codec::SyntaxTree::default(),
            Some("SIP payload is not valid UTF-8".to_owned()),
        );
    };
    let report = sip_formats::SipMessage::inspect_text(text);
    let mut tree = report.tree;
    let err = report.parsed.as_ref().err().map(|e| e.to_string());
    if let Ok(ref msg) = report.parsed
        && !msg.body.is_empty()
        && let Some(ct) = msg.content_type()
        && let Some(body_node) = tree
            .nodes
            .iter()
            .find(|n| n.name() == "body")
            .map(|n| (n.id, n.span.start.byte))
    {
        let child_tree = if ct.to_ascii_lowercase().contains("manscdp") {
            Some(sip_formats::ManscdpMessage::inspect_text(&msg.body).tree)
        } else if ct.to_ascii_lowercase().contains("sdp") {
            Some(sip_formats::Gb28181Sdp::inspect_text(&msg.body).tree)
        } else {
            None
        };
        if let Some(child) = child_tree {
            tree.mount_subtree(body_node.0, body_node.1, child);
        }
    }
    (slice.clone(), tree, err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mpegps_formats::{
        ProgramStreamMap, PsPackHeader, PsPesPacket, ScrClock, Timestamp33, stream_type,
    };
    use wire_codec::WireEncode;

    fn packet(sid: u8, pts: u64, payload: &[u8]) -> Vec<u8> {
        PsPesPacket {
            stream_id: sid,
            header_flags: Default::default(),
            extra_header_bytes: Bytes::new(),
            pts: Some(Timestamp33::new_masked(pts)),
            dts: None,
            payload: Bytes::copy_from_slice(payload),
        }
        .encode_to_vec()
        .unwrap()
    }

    #[test]
    fn adts_headers_are_not_indexed_as_audio_and_each_sid_gets_its_own_config() {
        let adts = [0xff, 0xf1, 0x4c, 0x80, 1, 0x3f, 0xfc, 0xaa, 0xbb];
        let pair = adts.repeat(2);
        let first = packet(stream_id::AUDIO_MIN, 90_000, &pair);
        let second = packet(stream_id::AUDIO_MIN + 1, 180_000, &pair);
        let source = ByteSource::from_bytes("audio.ps", Bytes::from([first, second].concat()));
        let draft = ingest_mpegps(&source).unwrap();
        assert_eq!(draft.tracks.len(), 2);
        for (index, track) in draft.tracks.iter().enumerate() {
            let frames: Vec<_> = draft
                .frames
                .iter()
                .filter(|f| f.track_id == track.id)
                .collect();
            assert_eq!(frames.len(), 3);
            assert_eq!(frames[0].kind, FrameKind::Config);
            let anchor = index as u64 * 1_000_000_000;
            let config = &draft.container_configs.audio_configs[&frames[0].id];
            assert_eq!(config.duration_us, Some(21_334));
            let format = config.config.audio_format().unwrap();
            assert_eq!(format.channels.count(), 2);
            assert_eq!(format.sample_rate.as_hz(), 48_000);
            for (frame, pts) in frames.iter().zip([anchor, anchor, anchor + 21_333_333]) {
                assert_eq!(
                    draft.frame_times[&frame.id].checked_nanos(),
                    Some(pts.into())
                );
                assert_eq!(
                    draft.container_configs.metadata(frame.id).decode_us,
                    Some((pts / 1000) as i64)
                );
            }
            let end = draft.packets[index].byte_range.end;
            for (frame, stop) in frames[1..].iter().zip([end - adts.len(), end]) {
                assert_eq!(frame.kind, FrameKind::Audio);
                assert_eq!(frame.payload_range, stop - 2..stop);
                let unit = &draft.sub_units[frame.sub_units[0].0 as usize];
                assert_eq!(unit.inspect_target, crate::targets::AAC_RAW_DATA_BLOCK);
                assert_eq!(unit.kind, crate::units::AAC_RAW_DATA_BLOCK);
                assert_eq!(
                    &source.as_slice()[frame.payload_range.clone()],
                    &[0xaa, 0xbb]
                );
                assert_eq!(
                    draft.container_configs.mpegps[&frame.id].payload,
                    std::slice::from_ref(&frame.payload_range)
                );
            }
        }
    }

    #[test]
    fn adts_programs_and_rates_are_specific_to_each_stream_and_configuration() {
        let sid = stream_id::AUDIO_MIN;
        let mono = [
            0xff, 0xf1, 0x8c, 0, 2, 0x5f, 0xfc, 0xa1, 0x18, 0x80, 0, 0, 0, 0, 1, 0x68, 0x20, 7,
        ];
        let next = [0xff, 0xf1, 0x8c, 0, 1, 0x7f, 0xfc, 1, 0x68, 0x20, 7];
        let stereo = [0xff, 0xf1, 0x50, 0x80, 1, 0x1f, 0xfc, 0x21];
        let bytes = [
            packet(sid, 0, &mono),
            packet(sid + 1, 0, &stereo),
            packet(sid, 1920, &[&next[..], &stereo].concat()),
        ]
        .concat();
        let draft = ingest_mpegps(&ByteSource::from_bytes("change.ps", bytes.into())).unwrap();
        assert_eq!(draft.tracks.len(), 2);
        assert_eq!(draft.frames.len(), 7);
        for (id, channels, rate, duration) in [
            (0, 1, 48_000, 21_334),
            (2, 2, 44_100, 23_220),
            (5, 2, 44_100, 23_220),
        ] {
            let entry = &draft.container_configs.audio_configs[&FrameId(id)];
            let format = entry.config.audio_format().unwrap();
            assert_eq!(format.channels.count(), channels);
            assert_eq!(format.sample_rate.as_hz(), rate);
            assert_eq!(entry.duration_us, Some(duration));
        }
        assert_eq!(draft.frames[4].track_id, draft.frames[1].track_id);
        assert_ne!(draft.frames[4].track_id, draft.frames[3].track_id);
        assert_eq!(
            draft.frame_times[&FrameId(6)].checked_nanos(),
            Some(42_666_666)
        );
        for frame in &draft.frames {
            if frame.kind == FrameKind::Config {
                assert!(frame.payload_range.is_empty() && frame.sub_units.is_empty());
            } else {
                assert_eq!(frame.kind, FrameKind::Audio);
                assert_eq!(frame.sub_units.len(), 1);
            }
        }
    }

    #[test]
    fn partial_program_maps_preserve_mapless_tracks_and_reset_reused_ids() {
        let video = stream_id::VIDEO_MIN;
        let audio = stream_id::AUDIO_MIN;
        let mapped = audio + 1;
        let adts = [0xff, 0xf1, 0x4c, 0x80, 1, 0x3f, 0xfc, 0xaa, 0xbb];
        let map = |v, kind| {
            ProgramStreamMap::with_streams(v, vec![(kind, mapped)])
                .unwrap()
                .encode_to_vec()
                .unwrap()
        };
        let key = [
            0, 0, 1, 0x67, 0x42, 0xc0, 0x0a, 0xda, 0x25, 0xb0, 0x11, 0, 0, 3, 0, 1, 0, 0, 3, 0,
            0x3c, 0x0f, 0x12, 0x26, 0xa0, 0, 0, 1, 0x68, 0xce, 0x0f, 0xc8, 0, 0, 1, 0x65, 0x88,
            0x84, 0x3a,
        ];
        let delta = [0, 0, 1, 0x41, 0x9a, 0x20, 0x26, 0x9c];
        let bytes = [
            packet(video, 0, &key),
            packet(audio, 0, &adts),
            packet(video, 4500, &[]),
            map(0, stream_type::G711A),
            packet(mapped, 0, &[0xd5; 160]),
            map(1, stream_type::G711U),
            map(2, stream_type::G711A),
            packet(mapped, 9000, &[0xd5; 160]),
            packet(audio, 9000, &adts),
            packet(video, 9000, &delta),
        ]
        .concat();
        let source = ByteSource::from_bytes("maps.ps", bytes.into());
        let draft = ingest_mpegps(&source).unwrap();
        assert_eq!(draft.tracks.len(), 4);
        let track = |n: usize| draft.frames[draft.packets[n].frame_id.unwrap().0 as usize].track_id;
        assert_eq!(track(0), track(9));
        assert_eq!(track(1), track(8));
        assert_ne!(track(4), track(7));
        assert_eq!(draft.packets[2].frame_id, None);
        assert!(draft.packets[2].extra_frame_ids.is_empty());
        for index in [0, 1, 4, 7] {
            let packet = &draft.packets[index];
            let frame = &draft.frames[packet.frame_id.unwrap().0 as usize];
            assert_ne!(frame.kind, FrameKind::Config);
            assert_eq!(packet.extra_frame_ids.len(), 1);
            let config = &draft.frames[packet.extra_frame_ids[0].0 as usize];
            assert_eq!(config.kind, FrameKind::Config);
            assert!(config.payload_range.is_empty() && config.sub_units.is_empty());
            assert_eq!(config.track_id, frame.track_id);
        }
    }

    #[test]
    fn a_timestamped_access_unit_can_span_several_file_packs() {
        let sid = stream_id::VIDEO_MIN;
        let map = ProgramStreamMap::with_streams(0, vec![(stream_type::H264, sid)])
            .unwrap()
            .encode_to_vec()
            .unwrap();
        let pack = PsPackHeader::try_new(ScrClock::default(), 1000, 0)
            .unwrap()
            .encode_to_vec()
            .unwrap();
        let continuation = PsPesPacket {
            stream_id: sid,
            header_flags: Default::default(),
            extra_header_bytes: Bytes::new(),
            pts: None,
            dts: None,
            payload: Bytes::from_static(&[0x88, 0x84, 0x21]),
        }
        .encode_to_vec()
        .unwrap();
        let bytes = [
            pack.clone(),
            map,
            packet(sid, 9000, &[0, 0, 1, 0x65]),
            pack,
            continuation,
            packet(sid, 18000, &[0, 0, 1, 0x41, 0x9a]),
        ]
        .concat();
        let source = ByteSource::from_bytes("sectors.ps", bytes.into());
        let draft = ingest_mpegps(&source).unwrap();
        assert_eq!(draft.frames.len(), 2);
        assert_eq!(draft.frames[0].packet_ids, [PacketId(2), PacketId(4)]);
        assert_eq!(draft.frames[1].packet_ids, [PacketId(5)]);
        assert_eq!(draft.frames[1].pts_ms, 100);
        assert!(draft.packets[3].frame_id.is_none());
    }

    #[test]
    fn interleaved_video_keeps_each_set_of_pes_ranges_separate() {
        let a = stream_id::VIDEO_MIN;
        let b = a + 1;
        let map =
            ProgramStreamMap::with_streams(0, vec![(stream_type::H264, a), (stream_type::H264, b)])
                .unwrap()
                .encode_to_vec()
                .unwrap();
        let bytes = [
            map,
            packet(b, 0, &[0, 0]),
            packet(a, 9000, &[0, 0, 1, 0x65]),
            packet(b, 0, &[1, 0x65, 0x88, 0x84]),
            packet(a, 9000, &[0x90, 0x81]),
        ]
        .concat();
        let source = ByteSource::from_bytes("interleaved.ps", bytes.into());
        let draft = ingest_mpegps(&source).unwrap();
        let session = crate::Inputs::from_source(source, crate::formats::MPEG_PS).unwrap();
        assert_eq!(draft.frames.len(), 2);
        for (i, expected) in [[0, 0, 1, 0x65, 0x88, 0x84], [0, 0, 1, 0x65, 0x90, 0x81]]
            .iter()
            .enumerate()
        {
            let frame = &draft.frames[i];
            assert_eq!(
                frame.packet_ids,
                [PacketId(1 + i as u32), PacketId(3 + i as u32)]
            );
            assert_eq!(frame.pts_ms, i as i64 * 100);
            let spans = &draft.container_configs.mpegps[&frame.id].payload;
            let frame = session.frame(frame.id).unwrap();
            assert_eq!(session.sample_ranges(frame), spans.as_slice());
            assert_eq!(
                session
                    .frame_spans(frame.id)
                    .map(|s| s.range)
                    .collect::<Vec<_>>(),
                *spans
            );
            assert_eq!(
                &session.sample_bytes(frame, expected.len()).unwrap()[..],
                expected
            );
            assert!(session.sample_bytes(frame, expected.len() - 1).is_err());
            let unit = session.sub_units_of(frame.id)[0];
            assert_eq!(unit.inspect_target, crate::targets::H264_NALU);
            let view = crate::inspect_lineage_node(
                &session,
                session
                    .resolve_lineage(crate::EntityAnchor::SubUnit(unit.id))
                    .active_node()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(view.target, crate::targets::H264_NALU);
            assert_eq!(&view.raw_bytes[..], &expected[3..]);
            assert_eq!(
                session
                    .unit_ranges(unit)
                    .iter()
                    .map(Range::len)
                    .sum::<usize>(),
                3
            );
            if i == 1 {
                assert!(
                    matches!(view.backing,crate::ByteBacking::Reassembled { source_ranges,.. } if source_ranges==session.unit_ranges(unit))
                );
            }
        }
    }

    #[test]
    fn missing_reference_follows_the_slice_payload_across_pes_boundaries() {
        let sid = stream_id::VIDEO_MIN;
        let map = ProgramStreamMap::with_streams(0, vec![(stream_type::HEVC, sid)])
            .unwrap()
            .encode_to_vec()
            .unwrap();
        let annex_b = |units: &[&[u8]]| {
            units
                .iter()
                .flat_map(|unit| [0, 0, 1].into_iter().chain(unit.iter().copied()))
                .collect::<Vec<_>>()
        };
        let units = crate::demo::HEVC_MISSING_REFERENCE;
        let key = packet(sid, 0, &annex_b(&units[..3]));
        let mut delta = annex_b(&units[3..]);
        let slice = delta.len() - units[4].len();
        let filler = delta.len();
        delta.extend_from_slice(&[0, 0, 1, 0x4c, 1, 0xff, 0x80]);

        // Same PTS, different splits. An AUD and B slice can share a PES,
        // and a split start code need not belong to the slice's first PES.
        for (split, owner) in [
            (filler, PacketId(2)),
            (slice + 1, PacketId(2)),
            (slice, PacketId(3)),
            (slice - 1, PacketId(3)),
        ] {
            let bytes = [
                map.clone(),
                key.clone(),
                packet(sid, 9000, &delta[..split]),
                packet(sid, 9000, &delta[split..]),
            ]
            .concat();
            let source = ByteSource::from_bytes("missing.ps", bytes.into());
            let session = crate::Inputs::from_source(source, crate::formats::MPEG_PS).unwrap();
            let warning = session
                .diagnostics
                .iter()
                .find(|issue| issue.code == "MISSING_REFERENCE")
                .unwrap();
            let frame = session.frame(warning.frame_id.unwrap()).unwrap();
            assert_eq!(frame.packet_ids, [PacketId(2), PacketId(3)]);
            assert_eq!(warning.packet_id, Some(owner), "split at {split}");
            assert!(
                session
                    .issues_for_packet(owner)
                    .any(|issue| issue == warning)
            );
            let lineage = session.resolve_lineage(crate::EntityAnchor::Issue(warning.id));
            assert_eq!(lineage.active_node().unwrap().packet_id, Some(owner));
        }
    }

    #[test]
    fn each_nal_has_its_own_target_even_when_a_start_code_crosses_pes() {
        let sid = stream_id::VIDEO_MIN;
        let map = ProgramStreamMap::with_streams(0, vec![(stream_type::H264, sid)])
            .unwrap()
            .encode_to_vec()
            .unwrap();
        let bytes = [
            map,
            packet(sid, 0, &[0, 0, 1, 0x09, 0xf0, 0, 0]),
            packet(sid, 0, &[1, 0x65, 0x88]),
            packet(sid, 0, &[0x84, 0, 0]),
        ]
        .concat();
        let source = ByteSource::from_bytes("nal.ps", bytes.into());
        let session = crate::Inputs::from_source(source, crate::formats::MPEG_PS).unwrap();
        let frame = &session.frames[0];
        let units = session.sub_units_of(frame.id);
        assert_eq!(units.len(), 2);
        for (unit, expected) in units.iter().zip([&[0x09, 0xf0][..], &[0x65, 0x88, 0x84]]) {
            let lineage = session.resolve_lineage(crate::EntityAnchor::SubUnit(unit.id));
            let view =
                crate::inspect_lineage_node(&session, lineage.active_node().unwrap()).unwrap();
            assert_eq!(view.target, crate::targets::H264_NALU);
            assert_eq!(&view.raw_bytes[..], expected);
        }
        assert_eq!(session.unit_ranges(units[1]).len(), 2);
    }

    #[test]
    fn declarations_survive_without_pes_and_removed_sids_start_new_tracks() {
        let sid = stream_id::VIDEO_MIN;
        let map = |v, entries| {
            ProgramStreamMap::with_streams(v, entries)
                .unwrap()
                .encode_to_vec()
                .unwrap()
        };
        let data = [
            map(0, vec![(stream_type::MPEG4_VIDEO, sid)]),
            map(1, vec![]),
            map(2, vec![(stream_type::MPEG4_VIDEO, sid)]),
        ]
        .concat();
        let source = ByteSource::from_bytes("map.ps", Bytes::from(data));
        let draft = ingest_mpegps(&source).unwrap();
        assert_eq!(draft.tracks.len(), 2);
        assert!(draft.frames.is_empty());
        assert!(
            draft
                .tracks
                .iter()
                .all(|t| t.source_track_id == Some(u32::from(sid)))
        );
    }

    #[test]
    fn unavailable_video_keeps_track_and_packets_without_stealing_audio_or_the_next_au() {
        const SID: u8 = stream_id::VIDEO_MIN;
        const AUDIO: u8 = stream_id::AUDIO_MIN;
        let map = |version, ty| {
            ProgramStreamMap::with_streams(version, vec![(ty, SID), (stream_type::G711A, AUDIO)])
                .unwrap()
                .encode_to_vec()
                .unwrap()
        };
        let input = [
            map(1, stream_type::MPEG2_VIDEO),
            packet(SID, 0, &[0, 0, 1, 0xb3, 0x14, 0, 0xc0]),
            packet(AUDIO, 0, &[0xd5; 160]),
            map(2, stream_type::H264),
            packet(SID, 9000, &[0, 0]),
            packet(SID, 9000, &[1, 0x65, 0x88, 0x84, 0x21]),
            packet(SID, 18000, &[0, 0, 1, 0x41, 0x9a, 0x20, 0x26]),
        ];
        let raw = input.concat();
        let source = ByteSource::from_bytes("mixed.ps", Bytes::from(raw));
        let draft = ingest_mpegps(&source).unwrap();
        assert_eq!(draft.packets.len(), input.len());
        assert_eq!(draft.tracks.len(), 3);
        let unavailable = draft
            .tracks
            .iter()
            .find(|t| t.codec.id().is_none())
            .unwrap();
        assert_eq!(unavailable.source_track_id, Some(u32::from(SID)));
        assert_eq!(unavailable.kind, TrackKind::Video);
        assert!(
            !draft
                .frames
                .iter()
                .any(|frame| frame.track_id == unavailable.id)
        );
        let caps = &draft.container_configs.mpeg_tracks[&unavailable.id];
        assert!(
            caps.discovered && !caps.indexed && !caps.demux_supported && !caps.preview_compatible
        );
        assert_eq!(
            caps.reason,
            Some(TrackCapabilityReason::UnsupportedElementaryStream {
                stream_type: stream_type::MPEG2_VIDEO
            })
        );
        let audio = draft
            .frames
            .iter()
            .find(|frame| frame.kind == FrameKind::Audio)
            .unwrap();
        assert_eq!(audio.packet_ids, [PacketId(2)]);
        assert_eq!(
            &source.as_slice()[audio.payload_range.clone()],
            &[0xd5; 160]
        );
        let frames: Vec<_> = draft
            .frames
            .iter()
            .filter(|frame| frame.codec == crate::codecs::AVC)
            .collect();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].packet_ids, [PacketId(4), PacketId(5)]);
        assert_eq!(frames[1].packet_ids, [PacketId(6)]);
        for (frame, expected) in frames.iter().zip([
            &[0, 0, 1, 0x65, 0x88, 0x84, 0x21][..],
            &[0, 0, 1, 0x41, 0x9a, 0x20, 0x26],
        ]) {
            let ranges = &draft.container_configs.mpegps[&frame.id].payload;
            let actual: Vec<u8> = ranges
                .iter()
                .flat_map(|range| &source.as_slice()[range.clone()])
                .copied()
                .collect();
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn mapless_unidentified_video_is_discoverable_without_fictitious_samples() {
        let raw = packet(
            stream_id::VIDEO_MIN,
            0,
            &[0, 0, 1, 0xb3, 0x14, 0, 0xc0, 0x23],
        );
        let source = ByteSource::from_bytes("unknown.ps", Bytes::from(raw));
        let session = crate::Inputs::from_source(source, crate::formats::MPEG_PS).unwrap();
        assert_eq!(session.tracks.len(), 1);
        assert!(session.frames.is_empty());
        assert_eq!(session.packets.len(), 1);
        assert_eq!(
            session.track_capabilities(TrackId(0)).unwrap().reason,
            Some(TrackCapabilityReason::UnidentifiedElementaryStream)
        );
    }

    #[test]
    fn ingest_mpegps_records_exact_pes_payload_ranges_and_propagates_errors() {
        let mut buf = Vec::new();
        let pack = PsPackHeader::try_new(ScrClock::default(), 1000, 0).unwrap();
        buf.extend_from_slice(&pack.encode_to_vec().unwrap());
        let psm = ProgramStreamMap::with_streams(1, vec![(stream_type::G711A, 0xC0)]).unwrap();
        buf.extend_from_slice(&psm.encode_to_vec().unwrap());
        let audio_bytes = vec![0xD5u8; 160];
        let pes = PsPesPacket {
            stream_id: 0xC0,
            header_flags: Default::default(),
            extra_header_bytes: Bytes::new(),
            pts: Some(Timestamp33::new_masked(0)),
            dts: None,
            payload: Bytes::from(audio_bytes.clone()),
        };
        let pes_start = buf.len();
        buf.extend_from_slice(&pes.encode_to_vec().unwrap());
        let pes_end = buf.len();

        let source = ByteSource::from_bytes("test.ps", Bytes::from(buf));
        let draft = ingest_mpegps(&source).unwrap();
        let audio_frame = draft
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Audio)
            .expect("audio frame");
        assert_eq!(audio_frame.byte_range, pes_start..pes_end);
        assert_eq!(audio_frame.payload_range.len(), 160);
        assert_eq!(
            &source.as_slice()[audio_frame.payload_range.clone()],
            audio_bytes.as_slice()
        );

        let sub = &draft.sub_units[audio_frame.sub_units[0].0 as usize];
        assert_eq!(sub.kind, crate::units::G711_FRAME);
        assert_eq!(sub.byte_range, audio_frame.payload_range);
        let audio_track = &draft.tracks[audio_frame.track_id.0 as usize];
        assert_eq!(audio_track.sample_rate, Some(8_000));
        assert_eq!(audio_track.channels, Some(1));

        // Corrupt trailing bytes must return an error instead of silently swallowing.
        let mut corrupt = source.as_slice().to_vec();
        corrupt.extend_from_slice(&[0x00, 0x00, 0x01, 0xBC, 0x00, 0x02, 0xFF, 0xFF]);
        assert!(
            ingest_mpegps(&ByteSource::from_bytes("corrupt.ps", Bytes::from(corrupt))).is_err()
        );
    }

    #[test]
    fn ingest_mpegps_populates_video_and_audio_track_metadata() {
        use codec_common::{
            FrameType, MediaFrameTimestamp,
            audio::{
                AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, G711Config,
                SampleFormat, SampleRate,
            },
            video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
        };
        use codec_h264::{
            avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
            nalu::NalUnit,
            pps::Pps,
            sps::{Sps, chroma_format_idc::ChromaFormatIdc},
        };
        use mpegps_adapter::MpegPsMuxer;

        let sps_nalu = NalUnit::decode_exact(Bytes::from_static(&[
            0x67, 0x64, 0x00, 0x0a, 0xac, 0xd9, 0x44, 0x26, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00,
            0x04, 0x00, 0x00, 0x03, 0x00, 0x28, 0x3c, 0x48, 0x96, 0x58,
        ]))
        .unwrap();
        let pps_nalu =
            NalUnit::decode_exact(Bytes::from_static(&[0x68, 0xcb, 0x83, 0xcb, 0x20])).unwrap();
        let idr_nalu =
            NalUnit::decode_exact(Bytes::from_static(&[0x65, 0x88, 0x84, 0x00, 0x10])).unwrap();
        let sps = Sps::try_from(&sps_nalu).unwrap();
        let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nalu)).unwrap();
        let vcfg =
            VideoConfig::from(AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap());
        let expected_dims = vcfg.dimensions().expect("SPS dimensions");

        let mut muxer = MpegPsMuxer::new();
        let mut ps = Vec::new();
        ps.extend_from_slice(
            &muxer
                .mux_frame(&media_core::MediaFrame::VideoConfig {
                    timestamp_nano: 0,
                    config: Box::new(vcfg),
                    layer_id: None,
                })
                .unwrap(),
        );
        ps.extend_from_slice(
            &muxer
                .mux_frame(
                    &media_core::MediaFrame::audio_config(0, AudioConfig::G711(G711Config::pcma()))
                        .unwrap(),
                )
                .unwrap(),
        );
        ps.extend_from_slice(
            &muxer
                .mux_frame(&media_core::MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_nano(0),
                    ),
                    payload: VideoFrameUnit::H264 {
                        nal_units: vec![idr_nalu],
                    },
                })
                .unwrap(),
        );
        ps.extend_from_slice(
            &muxer
                .mux_frame(&media_core::MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::G711ALawLogarithmicPCM,
                        FrameType::CodedFrames,
                        SampleRate::Hz8000,
                        SampleFormat::S16,
                        ChannelLayout::Mono,
                        0,
                    ),
                    payload: Bytes::from(vec![0xD5u8; 160]),
                })
                .unwrap(),
        );

        let source = ByteSource::from_bytes("meta.ps", Bytes::from(ps));
        let draft = ingest_mpegps(&source).unwrap();
        let video_track = draft
            .tracks
            .iter()
            .find(|t| t.kind == TrackKind::Video)
            .expect("video track");
        assert_eq!(
            (video_track.width, video_track.height),
            (Some(expected_dims.0), Some(expected_dims.1))
        );
        let audio_track = draft
            .tracks
            .iter()
            .find(|t| t.kind == TrackKind::Audio)
            .expect("audio track");
        assert_eq!(audio_track.sample_rate, Some(8_000));
        assert_eq!(audio_track.channels, Some(1));
    }
}
