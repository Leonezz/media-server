//! A raw NAL or OBU is a physical record. Without picture assembly it
//! contributes neither a decode/presentation timestamp nor a random access point.
use std::ops::Range;

use codec_vvc::{VvcAnnexB, VvcNaluType};
use wire_codec::nalu::{find_annexb_nalu_ranges, has_annexb_prefix};

use super::IngestDraft;
use crate::{
    AnalyzerError, AnalyzerResult, ByteSource, CodecKind, FrameId, FrameKind, IndexObserver,
    IndexPhase, InspectTarget, MediaFrame, MediaTrack, PacketId, PacketRecord, TrackCapabilities,
    TrackCapabilityReason, TrackId, TrackKind, codecs, targets, video,
};

pub(super) fn syntax_only(codec: &CodecKind) -> Box<TrackCapabilities> {
    Box::new(TrackCapabilities {
        discovered: true,
        demux_supported: true,
        // "indexed" counts complete media samples, not the units below.
        indexed: false,
        syntax_inspectable: true,
        preview_compatible: false,
        reason: Some(TrackCapabilityReason::NoPreviewDecoder {
            codec: codec.clone(),
        }),
    })
}

pub(super) fn vvc(
    source: &ByteSource,
    observer: &mut dyn IndexObserver,
) -> AnalyzerResult<IngestDraft> {
    let data = source.as_slice();
    if data.is_empty() {
        return Err(AnalyzerError::EmptyInput("VVC"));
    }
    if !has_annexb_prefix(data) {
        return Err(AnalyzerError::MissingNalUnits { bytes: data.len() });
    }
    let mut stream = Stream::new(source, codecs::VVC, "VVC Annex-B", targets::ANNEX_B);
    for (mut packet, payload) in find_annexb_nalu_ranges(data) {
        // The splitter puts leading_zero_8bits before the first start code.
        // Retain them on that first packet so every byte remains addressable.
        if stream.draft.packets.is_empty() {
            packet.start = 0;
        }
        stream.record(packet, payload, observer)?;
    }
    Ok(stream.draft)
}

pub(super) fn av2(
    source: &ByteSource,
    observer: &mut dyn IndexObserver,
) -> AnalyzerResult<IngestDraft> {
    let data = source.as_slice();
    if data.is_empty() {
        return Err(AnalyzerError::EmptyInput("AV2"));
    }
    let mut stream = Stream::new(source, codecs::AV2, "AV2 OBU", targets::AV2_OBU);
    let mut start = 0;
    while start < data.len() {
        let end = start + video::av2_unit_len(&data[start..]);
        stream.record(start..end, start..end, observer)?;
        start = end;
    }
    Ok(stream.draft)
}

struct Stream<'a> {
    source: &'a ByteSource,
    draft: IngestDraft,
    reader: video::Track,
    target: InspectTarget,
    label: &'static str,
}

impl<'a> Stream<'a> {
    fn new(
        source: &'a ByteSource,
        codec: CodecKind,
        label: &'static str,
        target: InspectTarget,
    ) -> Self {
        let mut draft = IngestDraft::default();
        draft.container_configs.video_track = Some(syntax_only(&codec));
        draft.tracks.push(MediaTrack {
            id: TrackId(0),
            kind: TrackKind::Video,
            codec,
            label: label.to_owned(),
            timescale: 0,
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
            source,
            draft,
            reader: video::Track::default(),
            target,
            label,
        }
    }

    fn record(
        &mut self,
        packet: Range<usize>,
        payload: Range<usize>,
        observer: &mut dyn IndexObserver,
    ) -> AnalyzerResult<()> {
        observer.checkpoint(IndexPhase::Reading {
            offset: packet.start,
            bytes: self.source.as_slice().len(),
        })?;
        let draft = &mut self.draft;
        let index = draft.frames.len();
        let id = FrameId(index as u32);
        let packet_id = PacketId(index as u32);
        let mut sub_units = Vec::new();
        let track = &mut draft.tracks[0];
        let result = self.reader.index(
            draft.container_configs.video.get(&track.codec),
            video::Packet {
                bytes: self.source.slice_bytes(payload.clone())?,
                start: payload.start,
                id,
                kind: FrameKind::Unit,
                framing: video::Framing::Unit,
                truncated: false,
                units: &mut draft.sub_units,
                children: &mut sub_units,
            },
        );
        let unit = sub_units
            .first()
            .and_then(|id| draft.sub_units.get(id.0 as usize));
        let missing_zero = payload.start - packet.start < VvcAnnexB::START_CODE_WITH_ZERO_BYTE_LEN
            && matches!(unit.map(|u| u.kind), Some(crate::SubUnitKind::Tagged {
                schema: crate::units::VVC_NALU, code
            }) if VvcNaluType::try_from(code).is_ok_and(|ty| ty.requires_zero_byte(index == 0)));
        let damaged = result.damaged || missing_zero;
        if let Some((width, height)) = result
            .dimensions
            .filter(|_| !damaged && track.width.is_none())
        {
            track.width = Some(width);
            track.height = Some(height);
        }
        let summary = match unit {
            Some(u) if missing_zero => format!("{} (missing required zero_byte)", u.label),
            Some(u) => u.label.clone(),
            None => format!("Damaged {} ({}B)", self.label, payload.len()),
        };
        draft.packets.push(PacketRecord {
            id: packet_id,
            index,
            arrival_us: 0,
            protocol: self.label.to_owned(),
            seq: None,
            byte_range: packet.clone(),
            frame_id: Some(id),
            extra_frame_ids: Vec::new(),
            inspect_target: self.target,
            summary: summary.clone(),
        });
        draft.frames.push(MediaFrame {
            id,
            track_id: track.id,
            index,
            kind: result.kind,
            codec: track.codec.clone(),
            dts_ms: 0,
            pts_ms: 0,
            cts_ms: 0,
            duration_ms: None,
            byte_range: packet,
            payload_range: payload,
            gop_index: 0,
            sub_units,
            packet_ids: vec![packet_id],
            is_corrupted: damaged,
            is_error_propagated: false,
            summary,
        });
        Ok(())
    }
}
