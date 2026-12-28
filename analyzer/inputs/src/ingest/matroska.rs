//! Sequential Matroska/WebM indexing. The format crate owns EBML,
//! lacing and physical ranges. This layer binds each track's configuration
//! and access units to the Analyzer's existing codec providers.
mod catalog;
mod sample;
pub(crate) use sample::video_framing;
#[cfg(test)]
mod tests;
mod time;

use std::ops::Range;

use matroska_formats::{DocType, Document, Record, Track, Value};
use tokio_util::bytes::Bytes;
use wire_codec::WireDecodeWith;
use yams_diagnostics::{Diagnostic, Reason, ResultExt, frame, reason};

use crate::{
    AnalysisSession, AnalyzerError, AnalyzerResult, ByteSource, FrameId, IndexObserver, IndexPhase,
    PacketId, TrackId, index::BuiltinSession,
};

use super::IngestDraft;

type Result<T> = std::result::Result<T, Fault>;

#[derive(Debug, thiserror::Error)]
enum Fault {
    #[error("Matroska track number or UID is not unique")]
    DuplicateTrack,
    #[error("no Matroska track for block {0}")]
    MissingTrack(u64),
    #[error("lacing is disabled for track {0}")]
    Lacing(u64),
    #[error("Matroska timestamp is not representable")]
    Timestamp,
    #[error("Matroska index exceeds the {what} budget")]
    Budget { what: &'static str },
}
impl Diagnostic for Fault {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::DuplicateTrack => reason!("matroska.duplicate_track"),
            Self::MissingTrack(n) => reason!("matroska.missing_track", track = *n),
            Self::Lacing(n) => reason!("matroska.lacing_disabled", track = *n),
            Self::Timestamp => reason!("matroska.timestamp"),
            Self::Budget { what } => reason!("matroska.index_limit", resource = *what),
        })
    }
}

#[track_caller]
fn at<T, E: std::error::Error + Diagnostic + Send + Sync + 'static>(
    value: std::result::Result<T, E>,
    offset: usize,
) -> AnalyzerResult<T> {
    value.ctx(AnalyzerError::InvalidRecord, |e| {
        frame!("analyzer.matroska", format = "Matroska", offset).with_reason(e.diagnostic())
    })
}

#[derive(Debug, Clone)]
struct Declaration {
    track: Box<Track>,
    packet: PacketId,
    start: usize,
}

/// A binding failure is local to this block. Its color bitstream and the
/// original BlockAdditions remain available for independent inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum VpxAlphaError {
    #[error("Unknown Matroska AlphaMode {0}")]
    Mode(u64),
    #[error("Cannot bind one alpha packet to multiple laced frames")]
    Laced,
    #[error("Missing VPx alpha BlockAdditional")]
    Missing,
    #[error("Multiple VPx alpha BlockAdditional elements")]
    Duplicate,
    #[error("Empty VPx alpha BlockAdditional")]
    Empty,
}

/// Physical block metadata remains available independently of the
/// keyframe and display decisions made by a codec.
#[derive(Clone, Debug)]
pub struct MatroskaSample {
    pub cluster_timestamp: u64,
    pub relative_timestamp: i16,
    pub lace_index: u8,
    pub lace_count: u16,
    pub keyframe: bool,
    pub invisible: bool,
    suppress_output: bool,
    pub discardable: Option<bool>,
    pub duration_ns: Option<u64>,
    pub discard_padding_ns: i64,
    pub length_size: Option<u8>,
    // Keep the common case (no external alpha) to a single pointer.
    alpha: Option<Box<std::result::Result<Range<usize>, VpxAlphaError>>>,
    prores: Option<mp4_formats::boxes::ProResSampleEntryKind>,
    pub(crate) audible: Option<crate::audio::recorded::Audible>,
}

impl MatroskaSample {
    /// Absolute source bytes of the independently coded VP8/VP9 alpha
    /// packet. Never extend the color access unit over EBML or other IDs.
    pub fn vpx_alpha(&self) -> std::result::Result<Option<Range<usize>>, VpxAlphaError> {
        self.alpha.as_deref().cloned().transpose()
    }

    /// The track's validated FourCC at this block, including CodecState.
    pub fn prores_format(&self) -> Option<[u8; 4]> {
        Some(self.prores?.fourcc().0)
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Records {
    pub(crate) document: Option<Document>,
    tracks: Vec<Declaration>,
    capabilities: Vec<crate::TrackCapabilities>,
    samples: crate::SnapshotVec<Option<MatroskaSample>>,
    pub(crate) duration_ms: Option<i64>,
    pub(crate) timestamp_scale: u64,
}

impl Records {
    pub(crate) fn timestamp_resolution_ns(&self, frame: &crate::MediaFrame) -> Option<u64> {
        self.sample(frame.id)?;
        let multiplier = self
            .tracks
            .get(frame.track_id.0 as usize)?
            .track
            .timestamp_scale;
        // Relative block timestamps are quantized in track ticks, even
        // though the presentation index stores their nanosecond values.
        Some(if multiplier == 1. {
            self.timestamp_scale
        } else {
            (self.timestamp_scale as f64 * multiplier).ceil() as u64
        })
    }

    pub(crate) fn capabilities(&self, id: TrackId) -> Option<&crate::TrackCapabilities> {
        self.capabilities.get(id.0 as usize)
    }
    pub(crate) fn capabilities_mut(
        &mut self,
        id: TrackId,
    ) -> Option<&mut crate::TrackCapabilities> {
        self.capabilities.get_mut(id.0 as usize)
    }
    pub(crate) fn sample(&self, id: FrameId) -> Option<&MatroskaSample> {
        self.samples.get(id.0 as usize)?.as_ref()
    }
}

pub trait MatroskaSession {
    fn matroska_document(&self) -> Option<Document>;
    fn matroska_track(&self, id: TrackId) -> Option<&Track>;
    fn matroska_track_packet(&self, id: TrackId) -> Option<PacketId>;
    fn matroska_sample(&self, id: FrameId) -> Option<&MatroskaSample>;
}

impl MatroskaSession for AnalysisSession {
    fn matroska_document(&self) -> Option<Document> {
        self.builtin()?.container_configs.matroska.document
    }
    fn matroska_track(&self, id: TrackId) -> Option<&Track> {
        Some(
            &self
                .builtin()?
                .container_configs
                .matroska
                .tracks
                .get(id.0 as usize)?
                .track,
        )
    }
    fn matroska_track_packet(&self, id: TrackId) -> Option<PacketId> {
        Some(
            self.builtin()?
                .container_configs
                .matroska
                .tracks
                .get(id.0 as usize)?
                .packet,
        )
    }
    fn matroska_sample(&self, id: FrameId) -> Option<&MatroskaSample> {
        self.builtin()?.container_configs.matroska.sample(id)
    }
}

pub(super) fn signature(bytes: &[u8]) -> bool {
    // A size prefix and DocType distinguish a Matroska document from
    // unrelated EBML and the raw AV1 FrameHeader heuristic.
    const PROBE_LIMIT: usize = 64 * 1024;
    bytes.starts_with(b"\x1a\x45\xdf\xa3")
        && Record::decode_with_prefix(&bytes[..bytes.len().min(PROBE_LIMIT)], Default::default())
            .is_ok_and(|(r, _)| matches!(r.value, Value::Header(_)))
}

pub(super) fn read(
    source: &ByteSource,
    observer: &mut dyn IndexObserver,
) -> AnalyzerResult<IngestDraft> {
    let bytes = source.slice_bytes(0..source.len())?;
    let mut draft = IngestDraft::default();
    let (catalog, mut records) = catalog::scan(&bytes, &mut draft, observer)?;
    let mut tracks = sample::prepare(&mut draft, &bytes, &mut records)?;
    for loc in catalog.blocks {
        let range = draft.packets[loc.packet.0 as usize].byte_range.clone();
        observer.checkpoint(IndexPhase::Reading {
            offset: range.start,
            bytes: bytes.len(),
        })?;
        let record = at(
            Record::decode_with_exact(bytes.slice(range.clone()), catalog.document.size_limit),
            range.start,
        )?;
        let Value::Frames(data) = record.value else {
            unreachable!("same immutable block and parser")
        };
        let number = data.block.track_number;
        let state = at(
            tracks.get_mut(&number).ok_or(Fault::MissingTrack(number)),
            range.start,
        )?;
        let block = sample::Input {
            packet: loc.packet,
            start: range.start + record.header_len,
            cluster: catalog.times[loc.cluster],
            scale: catalog.scale,
            data,
        };
        at(
            state.block(&mut draft, &bytes, &mut records, block),
            range.start,
        )?;
    }
    draft.container_configs.matroska = records;
    draft.container_configs.project = Some(|configs, id| {
        let sample = configs.matroska.sample(id)?;
        Some(super::RecordMetadata {
            sample: true,
            suppress_output: sample.suppress_output,
            ..Default::default()
        })
    });
    Ok(draft)
}

fn absolute(start: usize, range: Range<usize>) -> Range<usize> {
    start + range.start..start + range.end
}
