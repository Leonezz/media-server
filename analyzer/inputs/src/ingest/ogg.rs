//! Physical pages belong to the recording. Logical streams own sequence
//! continuity, packet assembly and codec timing. A chained stream always
//! starts a new track, even when the previous serial number is reused.
mod clock;
mod packet;
mod stream;
#[cfg(test)]
mod tests;

use std::{collections::HashMap, ops::Range};

use ogg_formats::Page;
use wire_codec::WireDecode;
use yams_diagnostics::{Diagnostic, Reason, ResultExt, frame, reason};

use crate::{
    AnalysisSession, AnalyzerError, AnalyzerResult, ByteBacking, ByteSource, FrameId,
    IndexObserver, IndexPhase, PacketId, PacketRecord, SourceUnit, TrackCapabilities, TrackId,
    audio::recorded::Audible, index::BuiltinSession, targets,
};

use super::{IngestDraft, Projection, UnitInput};

const MAX_TRACKS: usize = 1024;
const MAX_RECORDS: usize = 4_000_000;

#[derive(Debug, thiserror::Error)]
enum Fault {
    #[error("logical stream is missing its beginning page")]
    MissingStart,
    #[error("duplicate beginning page in the same logical stream")]
    DuplicateStart,
    #[error("expected Ogg page {expected}, received {actual}")]
    Sequence { expected: u32, actual: u32 },
    #[error("incomplete or unpaired Ogg packet continuation")]
    Continuation,
    #[error("invalid Ogg Opus header placement")]
    Header,
    #[error("invalid Opus granule position {granule} for {samples} samples")]
    Granule { granule: u64, samples: u64 },
    #[error("Ogg index exceeds the {what} budget")]
    Budget { what: &'static str },
}

impl Diagnostic for Fault {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::MissingStart => reason!("ogg.missing_start"),
            Self::DuplicateStart => reason!("ogg.duplicate_start"),
            Self::Sequence { expected, actual } => {
                reason!("ogg.sequence", expected = *expected, actual = *actual)
            }
            Self::Continuation => reason!("ogg.continuation"),
            Self::Header => reason!("ogg.opus_header"),
            Self::Granule { granule, samples } => {
                reason!("ogg.granule", granule = *granule, samples = *samples)
            }
            Self::Budget { what } => reason!("ogg.index_limit", resource = *what),
        })
    }
}

#[track_caller]
fn at<T, E: std::error::Error + Diagnostic + Send + Sync + 'static>(
    result: Result<T, E>,
    offset: usize,
    serial: u32,
) -> AnalyzerResult<T> {
    result.ctx(AnalyzerError::InvalidRecord, |e| {
        frame!("analyzer.ogg", format = "Ogg", offset, serial).with_reason(e.diagnostic())
    })
}

/// The chain ordinal distinguishes consecutive links of a physical file.
/// A missing EOS is recorded independently of completed packet data.
#[derive(Debug, Clone)]
pub struct OggStream {
    pub serial: u32,
    pub link: u32,
    pub codec: &'static str,
    pub beginning: PacketId,
    pub end: Option<PacketId>,
    pub capabilities: TrackCapabilities,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Records {
    streams: Vec<OggStream>,
    ranges: HashMap<FrameId, Vec<Range<usize>>>,
    pub(crate) audible: HashMap<FrameId, Audible>,
}

pub trait OggSession {
    fn ogg_stream(&self, id: TrackId) -> Option<&OggStream>;
}

impl OggSession for AnalysisSession {
    fn ogg_stream(&self, id: TrackId) -> Option<&OggStream> {
        self.builtin()?
            .container_configs
            .ogg
            .streams
            .get(id.0 as usize)
    }
}

impl Records {
    pub(crate) fn capabilities(&self, id: TrackId) -> Option<&TrackCapabilities> {
        self.streams
            .get(id.0 as usize)
            .map(|stream| &stream.capabilities)
    }

    pub(crate) fn fragments(&self, id: FrameId) -> Option<&[Range<usize>]> {
        self.ranges.get(&id).map(Vec::as_slice)
    }

    fn project(&self, input: UnitInput<'_>) -> Projection {
        let frame = input.frame;
        let unit = frame
            .sub_units
            .first()
            .and_then(|id| input.units.get(id.0 as usize));
        let target = unit.map_or(crate::InspectTarget::RawBytes, |u| u.inspect_target);
        let backing = if let Some(parts) = self.fragments(frame.id) {
            let bytes = match input.source.gather_bytes(parts, packet::MAX_PACKET_BYTES) {
                Ok(value) => value,
                Err(e) => return Some(Err(e)),
            };
            ByteBacking::Reassembled {
                bytes,
                source_ranges: parts.to_vec(),
            }
        } else {
            ByteBacking::StreamSlice {
                outer_range: frame.byte_range.clone(),
                layer_range: frame.payload_range.clone(),
            }
        };
        Some(Ok(vec![SourceUnit {
            unit: unit.map(|u| u.id),
            packet: None,
            target,
            backing,
            before: frame.payload_range.start,
            after: frame.payload_range.end,
        }]))
    }
}

pub(super) fn read(
    source: &ByteSource,
    observer: &mut dyn IndexObserver,
) -> AnalyzerResult<IngestDraft> {
    let bytes = source.slice_bytes(0..source.len())?;
    let mut draft = IngestDraft::default();
    let mut active = HashMap::new();
    let mut link = 0;
    let mut offset = 0;
    // Even a recording selected by extension must contain a complete page.
    loop {
        observer.checkpoint(IndexPhase::Reading {
            offset,
            bytes: bytes.len(),
        })?;
        let wrap = if offset == 0 {
            AnalyzerError::RecordingHeader
        } else {
            AnalyzerError::InvalidRecord
        };
        let (page, tail) = Page::decode_prefix(bytes.slice(offset..)).ctx(wrap, |e| {
            frame!("analyzer.ogg", format = "Ogg", offset).with_reason(e.diagnostic())
        })?;
        let serial = page.serial_number;
        at(page.verify_checksum(), offset, serial)?;
        let end = bytes.len() - tail.len();
        let index = draft.packets.len();
        if index >= MAX_RECORDS {
            return at(Err(Fault::Budget { what: "pages" }), offset, serial);
        }
        let id = PacketId(index as u32);
        draft.packets.push(PacketRecord {
            id,
            index,
            arrival_us: 0,
            protocol: "Ogg".into(),
            seq: None,
            byte_range: offset..end,
            frame_id: None,
            extra_frame_ids: Vec::new(),
            inspect_target: targets::OGG_PAGE,
            summary: format!("Ogg · {serial} · page {}", page.sequence_number),
        });
        if page.beginning {
            if active.contains_key(&serial) {
                return at(Err(Fault::DuplicateStart), offset, serial);
            }
            if draft.tracks.len() >= MAX_TRACKS {
                return at(Err(Fault::Budget { what: "streams" }), offset, serial);
            }
            if active.is_empty() && !draft.tracks.is_empty() {
                link += 1;
            }
            let state = stream::Stream::begin(&mut draft, link, id, &page);
            active.insert(serial, state);
        }
        let state = at(
            active.get_mut(&serial).ok_or(Fault::MissingStart),
            offset,
            serial,
        )?;
        state.page(&mut draft, source, id, offset, &page)?;
        if page.end {
            active.remove(&serial);
        }
        offset = end;
        if tail.is_empty() {
            break;
        }
    }
    for (serial, stream) in active {
        at(stream.check_tail(), offset, serial)?;
    }
    draft.container_configs.packet_units = Some(|configs, input| configs.ogg.project(input));
    Ok(draft)
}
