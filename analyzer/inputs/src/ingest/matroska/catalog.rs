//! Inventory before sample delivery permits Tracks after a Cluster and
//! Timestamp after a Block. Retain only packet IDs and clock slots for
//! pending blocks, not their laces, payloads or an EBML tree.
use std::collections::HashSet;

use matroska_formats::Reader;

use crate::{PacketRecord, targets};

use super::*;

const MAX_TRACKS: usize = 1024;
const MAX_RECORDS: usize = 4_000_000;

pub(super) struct BlockLocation {
    pub packet: PacketId,
    pub cluster: usize,
}
pub(super) struct Catalog {
    pub document: Document,
    pub blocks: Vec<BlockLocation>,
    pub times: Vec<u64>,
    pub scale: u64,
}

pub(super) fn scan(
    bytes: &Bytes,
    draft: &mut IngestDraft,
    observer: &mut dyn IndexObserver,
) -> AnalyzerResult<(Catalog, Records)> {
    let mut records = Records::default();
    let mut info = None;
    let mut blocks = Vec::new();
    let mut times = Vec::new();
    let mut numbers = HashSet::new();
    let mut uids = HashSet::new();
    let mut protocol = "Matroska";
    for entry in Reader::new(bytes.clone()) {
        let wrap = if draft.packets.is_empty() {
            AnalyzerError::RecordingHeader
        } else {
            AnalyzerError::InvalidRecord
        };
        let item = entry.ctx(wrap, |e| {
            frame!("analyzer.matroska", format = "Matroska", offset = e.offset)
                .with_reason(e.diagnostic())
        })?;
        let offset = item.range.start;
        observer.checkpoint(IndexPhase::Reading {
            offset,
            bytes: bytes.len(),
        })?;
        let index = draft.packets.len();
        if index >= MAX_RECORDS {
            return at(Err(Fault::Budget { what: "elements" }), offset);
        }
        let packet = PacketId(index as u32);
        let start = item.body_start();
        let summary = match item.record.value {
            Value::Header(doc) => {
                if doc.kind == DocType::WebM {
                    protocol = "WebM";
                }
                draft.container_header_range = Some(item.range.clone());
                records.document = Some(doc);
                format!("EBML · {protocol} v{}", doc.version)
            }
            Value::Segment => "Segment".into(),
            Value::Info(i) => {
                let s = format!("Info · {} ns", i.timestamp_scale);
                info = Some((offset, i));
                s
            }
            Value::Tracks => "Tracks".into(),
            Value::Track(track) => {
                if records.tracks.len() >= MAX_TRACKS {
                    return at(Err(Fault::Budget { what: "tracks" }), offset);
                }
                if !numbers.insert(track.number) || !uids.insert(track.uid) {
                    return at(Err(Fault::DuplicateTrack), offset);
                }
                let s = format!("TrackEntry #{} · {}", track.number, track.codec_id);
                records.tracks.push(Declaration {
                    track,
                    packet,
                    start,
                });
                s
            }
            Value::Cluster => {
                times.push(0);
                "Cluster".into()
            }
            Value::Timestamp(timestamp) => {
                let value = timestamp.ticks;
                *times.last_mut().expect("Timestamp belongs to Cluster") = value;
                format!("Timestamp · {value}")
            }
            Value::Frames(data) => {
                blocks.push(BlockLocation {
                    packet,
                    cluster: times.len() - 1,
                });
                let name = if data.block.keyframe.is_some() {
                    "SimpleBlock"
                } else {
                    "BlockGroup"
                };
                format!(
                    "{name} · #{} · {} frame(s)",
                    data.block.track_number,
                    data.block.frames.len()
                )
            }
            Value::Crc32(_) => "CRC-32".into(),
            Value::Void => "Void".into(),
            Value::Other => format!("EBML {:#x} · {}B", item.record.header.id, item.range.len()),
        };
        draft.packets.push(PacketRecord {
            id: packet,
            index,
            arrival_us: 0,
            protocol: protocol.into(),
            seq: None,
            byte_range: item.range,
            frame_id: None,
            extra_frame_ids: Vec::new(),
            inspect_target: targets::MATROSKA_RECORD,
            summary,
        });
    }
    let document = records
        .document
        .expect("a complete reader requires an EBML header");
    let scale = info.as_ref().map_or(1_000_000, |(_, i)| i.timestamp_scale);
    records.timestamp_scale = scale;
    if let Some((offset, info)) = info
        && let Some(ticks) = info.duration
    {
        let ms = (ticks * scale as f64 / 1_000_000.).round();
        if ms >= i64::MAX as f64 {
            return at(Err(Fault::Timestamp), offset);
        }
        records.duration_ms = Some(ms as i64);
    }
    Ok((
        Catalog {
            document,
            blocks,
            times,
            scale,
        },
        records,
    ))
}
