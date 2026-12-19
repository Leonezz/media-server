use codec_vp8::frame::Vp8FrameHeader;
use codec_vp9::{header::Vp9FrameHeader, superframe::split_superframe};
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, SyntaxValue, WireCodecError, WireCodecResult,
    WireInspect, WireSchema,
};
use yams_diagnostics::{Diagnostic, Reason, reason};

use crate::{
    errors::AnalyzerResult,
    ingest::{IngestDraft, av1::Av1Index},
    model::{
        CodecKind, FrameId, FrameKind, InspectTarget, MediaFrame, MediaTrack, PacketId,
        PacketRecord, SubUnit, SubUnitId, SubUnitKind, TrackId, TrackKind,
    },
    source::ByteSource,
};

const IVF_HEADER_LEN: usize = 32;

#[derive(Debug, thiserror::Error)]
pub enum IvfHeaderError {
    #[error("missing DKIF signature")]
    Signature,
    #[error("header_size {declared} is below the {IVF_HEADER_LEN}-byte minimum")]
    HeaderSize { declared: u16 },
    #[error("could not read IVF header fields")]
    Wire(#[from] WireCodecError),
}

impl Diagnostic for IvfHeaderError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Signature => reason!("ivf.signature", byte_offset = 0usize),
            Self::HeaderSize { declared } => reason!(
                "ivf.header_size",
                byte_offset = 6usize,
                declared = *declared,
                minimum = IVF_HEADER_LEN
            ),
            Self::Wire(error) => return error.diagnostic(),
        })
    }
}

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
    type Error = IvfHeaderError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = Self::F;
        c.try_map_array(f.signature, |signature| {
            if signature == *b"DKIF" {
                Ok(signature)
            } else {
                Err(IvfHeaderError::Signature)
            }
        })?;
        c.annotate_field(f.signature, || (SyntaxValue::Text("DKIF".into()), None));
        c.u16_le(f.version)?;
        let header_size = usize::from(c.try_map_u16_le(f.header_size, |declared| {
            if usize::from(declared) < IVF_HEADER_LEN {
                Err(IvfHeaderError::HeaderSize { declared })
            } else {
                Ok(declared)
            }
        })?);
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
    ingest_ivf_observed(source, &mut ())
}

pub(super) fn ingest_ivf_observed(
    source: &ByteSource,
    observer: &mut dyn crate::IndexObserver,
) -> AnalyzerResult<IngestDraft> {
    let bytes = source.as_slice();
    let header = match IvfHeader::decode_wire(&mut ByteReader::from_slice(bytes)) {
        Ok(header) => header,
        Err(IvfHeaderError::Wire(WireCodecError::UnexpectedEof { .. }))
            if bytes.starts_with(b"DKIF") =>
        {
            return Ok(IngestDraft {
                container_header_range: Some(0..bytes.len()),
                ..Default::default()
            });
        }
        Err(err) => return Err(err.into()),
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
            source_track_id: None,
            init_packet: None,
            container_info: None,
        }],
        ..Default::default()
    };

    let mut offset = header.header_size;
    let mut gop_index = 0u32;
    let mut av1 = Av1Index::default();

    while offset < bytes.len() {
        observer.checkpoint(crate::IndexPhase::Reading {
            offset,
            bytes: bytes.len(),
        })?;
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
                // Only the first picture determines the sample's random access
                // point, but a broken index or any invalid header damages it.
                match split_superframe(source.slice_bytes(payload_range.clone())?) {
                    Ok(frames) => {
                        for (index, bytes) in frames.iter().enumerate() {
                            match Vp9FrameHeader::inspect(bytes) {
                                Ok(header) if index == 0 => is_key = header.is_keyframe(),
                                Ok(_) => {}
                                Err(_) => is_corrupted = true,
                            }
                        }
                    }
                    Err(_) => is_corrupted = true,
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
