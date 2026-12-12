use codec_av1::{
    obu::{Av1Obu, Av1ObuType},
    seq::{Av1SequenceHeader, is_av1_frame_obu_keyframe},
};
use codec_vp8::frame::Vp8FrameHeader;
use codec_vp9::header::Vp9FrameHeader;
use tokio_util::bytes::Bytes;
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, SyntaxValue, WireCodecError, WireCodecResult, WireDecode,
    WireInspect, WireSchema,
};

use crate::{
    errors::{AnalyzerError, AnalyzerResult},
    ingest::IngestDraft,
    model::{
        CodecKind, FrameId, FrameKind, InspectTarget, MediaFrame, MediaTrack, PacketId,
        PacketRecord, SubUnit, SubUnitId, SubUnitKind, TrackId, TrackKind,
    },
    source::ByteSource,
};

const IVF_HEADER_LEN: usize = 32;

#[derive(WireSchema)]
#[wire(name = "ivf_header")]
#[wire_transient(signature)]
#[wire_transient(version)]
#[wire_transient(frame_count)]
#[wire_transient(reserved)]
#[wire_transient(extension)]
pub(crate) struct IvfHeader {
    header_size: usize,
    fourcc: [u8; 4],
    width: u16,
    height: u16,
    timebase_denominator: u32,
    timebase_numerator: u32,
}

impl WireInspect for IvfHeader {
    type Error = WireCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> WireCodecResult<Self> {
        let f = Self::F;
        if c.array::<4>(f.signature)? != *b"DKIF" {
            return Err(WireCodecError::InvalidData("missing DKIF signature"));
        }
        c.annotate_field(f.signature, || (SyntaxValue::Text("DKIF".into()), None));
        c.u16_le(f.version)?;
        let header_size = usize::from(c.u16_le(f.header_size)?).max(IVF_HEADER_LEN);
        let fourcc = c.array::<4>(f.fourcc)?;
        if let Ok(name) = std::str::from_utf8(&fourcc) {
            c.annotate_field(f.fourcc, || {
                (SyntaxValue::Text(name.to_owned().into()), None)
            });
        }
        let width = c.u16_le(f.width)?;
        let height = c.u16_le(f.height)?;
        let timebase_denominator = c.u32_le(f.timebase_denominator)?;
        let timebase_numerator = c.u32_le(f.timebase_numerator)?;
        c.u32_le(f.frame_count)?;
        c.u32_le(f.reserved)?;
        if header_size > IVF_HEADER_LEN {
            c.advance(f.extension, header_size - IVF_HEADER_LEN)?;
        }
        Ok(Self {
            header_size,
            fourcc,
            width,
            height,
            timebase_denominator,
            timebase_numerator,
        })
    }
}

#[derive(WireSchema)]
#[wire(name = "ivf_frame")]
#[wire_transient(payload)]
pub(crate) struct IvfFrame {
    frame_size: u32,
    timestamp: u64,
}

impl IvfFrame {
    // Ingestion only needs the prefix. Retain short payloads for inspection.
    fn read_header(c: &mut impl ByteCursor) -> WireCodecResult<Self> {
        Ok(Self {
            frame_size: c.u32_le(Self::F.frame_size)?,
            timestamp: c.u64_le(Self::F.timestamp)?,
        })
    }
}

impl WireInspect for IvfFrame {
    type Error = WireCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> WireCodecResult<Self> {
        let frame = Self::read_header(c)?;
        c.bytes(Self::F.payload, frame.frame_size as usize)?;
        Ok(frame)
    }
}

/// Ingest an IVF container (`DKIF` file header + 12-byte frame headers) carrying AV1/VP8/VP9.
pub fn ingest_ivf(source: &ByteSource) -> AnalyzerResult<IngestDraft> {
    let bytes = source.as_slice();
    let header = match IvfHeader::decode_wire(&mut ByteReader::from_slice(bytes)) {
        Ok(header) => header,
        Err(WireCodecError::UnexpectedEof { .. }) if bytes.starts_with(b"DKIF") => {
            return Ok(IngestDraft {
                container_header_range: Some(0..bytes.len()),
                ..Default::default()
            });
        }
        Err(err) => {
            return Err(AnalyzerError::ParseFailed {
                context: "IVF header".to_owned(),
                detail: err.to_string(),
            });
        }
    };
    let codec = match &header.fourcc {
        b"AV01" => CodecKind::Av1,
        b"VP80" => CodecKind::Vp8,
        b"VP90" => CodecKind::Vp9,
        other => CodecKind::Unknown(String::from_utf8_lossy(other).into_owned()),
    };
    let width = u32::from(header.width);
    let height = u32::from(header.height);
    let tb_den = header.timebase_denominator.max(1);
    let tb_num = header.timebase_numerator.max(1);

    let track_id = TrackId(0);
    let mut draft = IngestDraft {
        container_header_range: Some(0..header.header_size),
        tracks: vec![MediaTrack {
            id: track_id,
            kind: TrackKind::Video,
            codec: codec.clone(),
            label: format!("IVF ({} {}x{})", codec.short_name(), width, height),
            timescale: tb_den,
            decoder_config: None,
            width: Some(width),
            height: Some(height),
            sample_rate: None,
            channels: None,
        }],
        ..Default::default()
    };

    let mut offset = header.header_size;
    let mut gop_index = 0u32;
    let mut av1 = Av1Index::default();

    while offset < bytes.len() {
        let mut reader = ByteReader::from_slice(&bytes[offset..]);
        let Ok(frame) = IvfFrame::read_header(&mut reader) else {
            let index = draft.packets.len();
            draft.packets.push(PacketRecord {
                id: PacketId(index as u32),
                index,
                arrival_us: draft.packets.last().map_or(0, |p| p.arrival_us),
                protocol: "IVF".into(),
                seq: Some(index as u32),
                byte_range: offset..bytes.len(),
                frame_id: None,
                extra_frame_ids: Vec::new(),
                inspect_target: InspectTarget::IvfFrame,
                summary: "Truncated IVF frame header".into(),
            });
            break;
        };
        let pts_ticks = frame.timestamp;
        let payload_start = bytes.len() - reader.remaining();
        let declared_end = payload_start.saturating_add(frame.frame_size as usize);
        let truncated = declared_end > bytes.len();
        let payload_end = declared_end.min(bytes.len());
        let frame_range = offset..payload_end;
        let payload_range = payload_start..payload_end;
        let time = crate::FrameTime {
            domain: crate::ClockDomain::MediaPts { timescale: tb_den },
            ticks: pts_ticks,
            elapsed_ticks: pts_ticks.into(),
            numerator: tb_num,
            denominator: tb_den,
        };
        let pts_ms = time.micros() / 1000;

        let frame_id = FrameId(draft.frames.len() as u32);
        draft.frame_times.insert(frame_id, time);
        let packet_id = PacketId(draft.packets.len() as u32);
        let payload = &bytes[payload_range.clone()];

        let mut is_key = false;
        let mut is_corrupted = truncated;
        let mut sub_units = Vec::new();

        let summary = match codec {
            CodecKind::Av1 => {
                let (key, err) = av1.collect_payload(
                    source.slice_bytes(payload_range.clone())?,
                    payload_start,
                    frame_id,
                    &mut draft.sub_units,
                    &mut sub_units,
                );
                is_key = key;
                is_corrupted |= err;
                format!(
                    "IVF AV1 frame #{} ({} units, {}B)",
                    draft.frames.len(),
                    sub_units.len(),
                    payload.len()
                )
            }
            CodecKind::Vp8 => {
                if let Ok(hdr) = Vp8FrameHeader::inspect(payload) {
                    is_key = hdr.kind.frame_type().is_keyframe();
                } else {
                    is_corrupted = true;
                }
                let sub_id = SubUnitId(draft.sub_units.len() as u32);
                draft.sub_units.push(SubUnit {
                    id: sub_id,
                    frame_id,
                    kind: SubUnitKind::Vp8Frame,
                    label: format!("VP8 Frame ({}B)", payload.len()),
                    byte_range: payload_range.clone(),
                    inspect_target: InspectTarget::Vp8Frame,
                });
                sub_units.push(sub_id);
                if is_key {
                    "VP8 Keyframe".to_owned()
                } else {
                    "VP8 Interframe".to_owned()
                }
            }
            CodecKind::Vp9 => {
                if let Ok(hdr) = Vp9FrameHeader::inspect(payload) {
                    is_key = hdr.is_keyframe();
                } else {
                    is_corrupted = true;
                }
                let sub_id = SubUnitId(draft.sub_units.len() as u32);
                draft.sub_units.push(SubUnit {
                    id: sub_id,
                    frame_id,
                    kind: SubUnitKind::Vp9Frame,
                    label: format!("VP9 Frame Header ({}B)", payload.len()),
                    byte_range: payload_range.clone(),
                    inspect_target: InspectTarget::Vp9FrameHeader,
                });
                sub_units.push(sub_id);
                if is_key {
                    "VP9 Keyframe".to_owned()
                } else {
                    "VP9 Interframe".to_owned()
                }
            }
            _ => format!("IVF Frame ({}B)", payload.len()),
        };

        if is_key {
            gop_index = gop_index.saturating_add(1);
        }

        draft.packets.push(PacketRecord {
            id: packet_id,
            index: draft.packets.len(),
            arrival_us: time.micros(),
            protocol: "IVF".to_owned(),
            seq: Some(draft.packets.len() as u32),
            byte_range: frame_range.clone(),
            frame_id: Some(frame_id),
            extra_frame_ids: Vec::new(),
            inspect_target: InspectTarget::IvfFrame,
            summary: summary.clone(),
        });

        draft.frames.push(MediaFrame {
            id: frame_id,
            track_id,
            index: draft.frames.len(),
            kind: if is_key {
                FrameKind::VideoKey
            } else {
                FrameKind::VideoDelta
            },
            codec: codec.clone(),
            dts_ms: pts_ms,
            pts_ms,
            cts_ms: 0,
            duration_ms: Some((tb_num as i64 * 1000 / tb_den as i64).max(1)),
            byte_range: frame_range,
            payload_range,
            gop_index,
            sub_units,
            packet_ids: vec![packet_id],
            is_corrupted,
            is_error_propagated: false,
            summary,
        });

        if truncated {
            break;
        }
        offset = payload_end;
    }

    Ok(draft)
}

/// Ingest a raw AV1 low-overhead OBU stream (`obu_has_size_field = 1`).
pub fn ingest_av1_obu(source: &ByteSource) -> AnalyzerResult<IngestDraft> {
    let bytes = source.as_slice();
    if bytes.is_empty() {
        return Err(AnalyzerError::ParseFailed {
            context: "AV1 OBU stream".to_owned(),
            detail: "input is empty".to_owned(),
        });
    }

    let track_id = TrackId(0);
    let mut draft = IngestDraft {
        tracks: vec![MediaTrack {
            id: track_id,
            kind: TrackKind::Video,
            codec: CodecKind::Av1,
            label: "AV1 Low-Overhead OBU".to_owned(),
            timescale: 1000,
            decoder_config: None,
            width: None,
            height: None,
            sample_rate: None,
            channels: None,
        }],
        ..Default::default()
    };

    let full_slice = source.slice_bytes(0..bytes.len())?;
    let mut reader = ByteReader::from_bytes(full_slice);
    let mut offset = 0usize;
    let mut pts_ms = 0i64;
    let mut gop_index = 0u32;
    let mut av1 = Av1Index::default();

    while !reader.is_empty() {
        let start = offset;
        let prev_rem = reader.remaining();
        let obu = match Av1Obu::decode(&mut reader) {
            Ok(o) => o,
            Err(err) => {
                let frame_id = FrameId(draft.frames.len() as u32);
                let pkt_id = PacketId(draft.packets.len() as u32);
                let range = start..bytes.len();
                draft.packets.push(PacketRecord {
                    id: pkt_id,
                    index: draft.packets.len(),
                    arrival_us: pts_ms * 1000,
                    protocol: "AV1-OBU".to_owned(),
                    seq: Some(draft.packets.len() as u32),
                    byte_range: range.clone(),
                    frame_id: Some(frame_id),
                    extra_frame_ids: Vec::new(),
                    inspect_target: InspectTarget::Av1Obu,
                    summary: format!("Corrupted OBU: {err}"),
                });
                draft.frames.push(MediaFrame {
                    id: frame_id,
                    track_id,
                    index: draft.frames.len(),
                    kind: FrameKind::VideoDelta,
                    codec: CodecKind::Av1,
                    dts_ms: pts_ms,
                    pts_ms,
                    cts_ms: 0,
                    duration_ms: None,
                    byte_range: range.clone(),
                    payload_range: range,
                    gop_index,
                    sub_units: Vec::new(),
                    packet_ids: vec![pkt_id],
                    is_corrupted: true,
                    is_error_propagated: false,
                    summary: format!("Corrupted AV1 OBU: {err}"),
                });
                break;
            }
        };
        let consumed = prev_rem - reader.remaining();
        let end = start + consumed;
        offset = end;

        let obu_type = obu.header.obu_type;
        let is_config = obu_type == Av1ObuType::SequenceHeader;
        let is_key = av1.is_keyframe(&obu);
        if is_key {
            gop_index = gop_index.saturating_add(1);
        }

        let frame_id = FrameId(draft.frames.len() as u32);
        let pkt_id = PacketId(draft.packets.len() as u32);
        let range = start..end;
        let mut sub_units = Vec::new();
        index_obu(
            &obu,
            range.clone(),
            frame_id,
            &mut draft.sub_units,
            &mut sub_units,
        );
        let kind = if is_config {
            FrameKind::Config
        } else if is_key {
            FrameKind::VideoKey
        } else {
            FrameKind::VideoDelta
        };
        let summary = format!("AV1 OBU {:?}", obu_type);

        draft.packets.push(PacketRecord {
            id: pkt_id,
            index: draft.packets.len(),
            arrival_us: pts_ms * 1000,
            protocol: "AV1-OBU".to_owned(),
            seq: Some(draft.packets.len() as u32),
            byte_range: range.clone(),
            frame_id: Some(frame_id),
            extra_frame_ids: Vec::new(),
            inspect_target: InspectTarget::Av1Obu,
            summary: summary.clone(),
        });
        draft.frames.push(MediaFrame {
            id: frame_id,
            track_id,
            index: draft.frames.len(),
            kind,
            codec: CodecKind::Av1,
            dts_ms: pts_ms,
            pts_ms,
            cts_ms: 0,
            duration_ms: if is_config { None } else { Some(33) },
            byte_range: range.clone(),
            payload_range: range,
            gop_index,
            sub_units,
            packet_ids: vec![pkt_id],
            is_corrupted: false,
            is_error_propagated: false,
            summary,
        });

        if !is_config && obu_type != Av1ObuType::TemporalDelimiter {
            pts_ms += 33;
        }
    }

    Ok(draft)
}

/// Sequence state needed to interpret the first bits of a frame OBU.
#[derive(Default)]
pub struct Av1Index {
    reduced_still_picture_header: bool,
}

impl Av1Index {
    fn is_keyframe(&mut self, obu: &Av1Obu) -> bool {
        match obu.header.obu_type {
            Av1ObuType::SequenceHeader => {
                self.reduced_still_picture_header =
                    Av1SequenceHeader::from_obu(obu).is_ok_and(|s| s.reduced_still_picture_header);
                false
            }
            Av1ObuType::Frame | Av1ObuType::FrameHeader => {
                is_av1_frame_obu_keyframe(&obu.payload, self.reduced_still_picture_header)
            }
            _ => false,
        }
    }

    /// Index low-overhead OBUs at absolute source offsets.
    /// Returns (contains a key frame, encountered a malformed OBU).
    pub fn collect_payload(
        &mut self,
        payload: Bytes,
        payload_start: usize,
        frame_id: FrameId,
        sub_units: &mut crate::SnapshotVec<SubUnit>,
        out_ids: &mut Vec<SubUnitId>,
    ) -> (bool, bool) {
        let mut reader = ByteReader::from_bytes(payload);
        let mut offset = payload_start;
        let mut is_key = false;
        while !reader.is_empty() {
            let remaining = reader.remaining();
            let Ok(obu) = Av1Obu::decode(&mut reader) else {
                return (is_key, true);
            };
            let end = offset + (remaining - reader.remaining());
            is_key |= self.is_keyframe(&obu);
            index_obu(&obu, offset..end, frame_id, sub_units, out_ids);
            offset = end;
        }
        (is_key, false)
    }
}

fn index_obu(
    obu: &Av1Obu,
    range: std::ops::Range<usize>,
    frame_id: FrameId,
    sub_units: &mut crate::SnapshotVec<SubUnit>,
    out_ids: &mut Vec<SubUnitId>,
) {
    let obu_type = obu.header.obu_type;
    let id = SubUnitId(sub_units.len() as u32);
    let end = range.end;
    sub_units.push(SubUnit {
        id,
        frame_id,
        kind: SubUnitKind::Av1Obu {
            obu_type: obu_type.as_u8(),
        },
        label: format!("OBU {obu_type:?} ({}B)", range.len()),
        byte_range: range,
        inspect_target: InspectTarget::Av1Obu,
    });
    out_ids.push(id);
    if obu_type == Av1ObuType::SequenceHeader && !obu.payload.is_empty() {
        let id = SubUnitId(sub_units.len() as u32);
        sub_units.push(SubUnit {
            id,
            frame_id,
            kind: SubUnitKind::Av1SequenceHeader,
            label: format!("AV1 Sequence Header ({}B)", obu.payload.len()),
            byte_range: end - obu.payload.len()..end,
            inspect_target: InspectTarget::Av1SequenceHeader,
        });
        out_ids.push(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_key_frame_obus_start_a_gop() {
        let bytes = Bytes::from_static(&[0x12, 0, 0x32, 1, 0x20, 0x1a, 1, 0, 0x32, 1, 0x80]);
        let source = ByteSource::from_bytes("frames.obu", bytes);
        let draft = ingest_av1_obu(&source).unwrap();
        assert_eq!(
            draft.frames.iter().map(|f| f.gop_index).collect::<Vec<_>>(),
            [0, 0, 1, 1]
        );
        assert_eq!(draft.frames[1].kind, FrameKind::VideoDelta);
        assert_eq!(draft.frames[2].kind, FrameKind::VideoKey);
        assert_eq!(draft.frames[3].kind, FrameKind::VideoDelta);
    }
}
