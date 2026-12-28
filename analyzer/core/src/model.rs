use crate::{
    ByteSource, FrameTime, InputFormat, SessionOrigin, SessionQueries, SnapshotVec, SourceId,
};
use serde::{Deserialize, Serialize};
use std::{ops::Range, sync::Arc};
use tokio_util::bytes::Bytes;

/// Half-open sample rectangle. Block probes use visible luma coordinates.
/// Reconstruction blocks use coded coordinates in their own component.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct BlockRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Reconstructed picture bounds in luma samples, excluding decoder padding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct PictureGeometry {
    /// Visible window relative to the coded picture origin.
    pub crop: BlockRect,
    pub coded_width: u32,
    pub coded_height: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prediction {
    Intra,
    Inter,
    Skip,
    Direct,
    Pcm,
    Palette,
}

impl Prediction {
    pub fn is_intra(self) -> bool {
        matches!(self, Self::Intra | Self::Pcm | Self::Palette)
    }
}

/// Vertical sampling grid of the reconstruction matrix. Field rows
/// alternate in the visible frame, regardless of their coding order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SampleRows {
    #[default]
    Frame,
    TopField,
    BottomField,
}

impl SampleRows {
    pub fn step(self) -> u32 {
        if self == Self::Frame { 1 } else { 2 }
    }

    pub fn grid_row(self, y: u32) -> u32 {
        y / self.step()
    }

    /// A field picture window must contain complete row pairs.
    pub fn grid_window(self, window: BlockRect) -> BlockRect {
        BlockRect {
            y: self.grid_row(window.y),
            height: self.grid_row(window.height),
            ..window
        }
    }

    /// Bound a contiguous coding rectangle in display coordinates.
    /// Only every step-th line starting from the first belongs to the grid.
    pub fn display_rect(self, rect: BlockRect) -> Option<BlockRect> {
        let y = self.display_row(rect.y)?;
        let last = self.display_row(rect.y.checked_add(rect.height.checked_sub(1)?)?)?;
        Some(BlockRect {
            y,
            height: last.checked_sub(y)?.checked_add(1)?,
            ..rect
        })
    }

    pub fn display_row(self, row: u32) -> Option<u32> {
        match self {
            Self::Frame => Some(row),
            Self::TopField => row.checked_mul(2),
            Self::BottomField => row.checked_mul(2)?.checked_add(1),
        }
    }
}

/// A codec can index fields separately in the bitstream, while the
/// analysis session retains one slot per referenced picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldReference {
    pub slot: u8,
    pub source: SampleRows,
    pub target: SampleRows,
}

/// Final predicted displacement in quarter-luma samples and its active list index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MotionVector {
    pub dx: i16,
    pub dy: i16,
    /// Original syntax index, including the selected field.
    pub ref_idx: u8,
    pub field: Option<FieldReference>,
}

impl MotionVector {
    /// Entry in the owning slice's picture reference list.
    pub fn slot(self) -> usize {
        usize::from(self.field.map_or(self.ref_idx, |f| f.slot))
    }

    pub fn display_pixels(self) -> [f32; 2] {
        self.display_delta().map(|v| v as f32 / 4.)
    }

    /// Quarter-luma displacement on the physical picture, after applying
    /// the vertical sample spacing and change of field parity.
    pub fn display_delta(self) -> [i32; 2] {
        let mut dy = i32::from(self.dy);
        if let Some(f) = self.field {
            let parity = |r| i32::from(r == SampleRows::BottomField);
            dy = dy * 2 + 4 * (parity(f.target) - parity(f.source));
        }
        [i32::from(self.dx), dy]
    }
}

/// Prediction at one location on the coded 4×4 luma grid. The rectangle
/// covers only visible samples, including partial cells along cropped edges.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PredictionCell {
    pub rows: SampleRows,
    /// Visible bounds. Only rows belonging to this grid are sampled.
    pub cell: BlockRect,
    pub slice_index: usize,
    pub mode: Prediction,
    /// An unused list has no vector. A zero displacement still uses a reference.
    pub motion: [Option<MotionVector>; 2],
}

impl PredictionCell {
    /// Number of active scanlines in a clipped 4×4 cell. A field's
    /// bounding rectangle also contains lines of the opposite field.
    pub fn sample_height(self) -> Option<u32> {
        let span = self.cell.height.checked_sub(1)?;
        let n = span / self.rows.step() + 1;
        ((1..=4).contains(&self.cell.width)
            && n <= 4
            && span.is_multiple_of(self.rows.step())
            && self.rows.display_row(self.rows.grid_row(self.cell.y)) == Some(self.cell.y))
        .then_some(n)
    }
}

#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct TrackId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FrameId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SubUnitId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PacketId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TransportId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SignalingId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DiagnosticId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Info,
}

impl DiagnosticSeverity {
    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Warning => "WARN",
            Self::Info => "INFO",
        }
    }
}

/// A structural check over a range of source bytes with no record owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContainerProblem {
    ValueMismatch { expected: u32, actual: u32 },
    Truncated { required_bytes: usize },
    Invalid,
}

/// Inputs selected by the diagnosing rule. A diagnostic on the same frame
/// does not automatically share its evidence. Resolve record references
/// against the snapshot carrying this issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DiagnosticEvidence {
    /// Half-open interval in the media source. An empty interval at EOF
    /// means that none of the required bytes arrived.
    Container {
        target: InspectTarget,
        start: usize,
        end: usize,
        problem: ContainerProblem,
    },
    RecordIntegrity,
    DecodeOrder {
        previous: FrameId,
        previous_us: i64,
        current_us: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticIssue {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<DiagnosticEvidence>,
    pub id: DiagnosticId,
    pub code: String,
    pub severity: DiagnosticSeverity,
    pub title: String,
    pub detail: String,
    pub frame_id: Option<FrameId>,
    pub packet_id: Option<PacketId>,
    pub timestamp_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold_ms: Option<i64>,
}

/// Stable identity key for a [`DiagnosticGroup`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DiagnosticGroupKey {
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_id: Option<TrackId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_label: Option<String>,
}

/// One occurrence inside a [`DiagnosticGroup`], aligned 1:1 with the issue record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticOccurrence {
    pub issue_id: DiagnosticId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_id: Option<FrameId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packet_id: Option<PacketId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_ms: Option<i64>,
}

/// Repeated diagnostics collapsed by stable finding code and track or
/// stream label while preserving counts, measured ranges, threshold, worst
/// example, and 1:1 links to every individual record and timestamp.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticGroup {
    pub code: String,
    pub severity: DiagnosticSeverity,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_id: Option<TrackId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_label: Option<String>,
    pub count: usize,
    pub title: String,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_measured_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_measured_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threshold_ms: Option<i64>,
    pub worst_issue_id: DiagnosticId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worst_frame_id: Option<FrameId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worst_packet_id: Option<PacketId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worst_timestamp_ms: Option<i64>,
    pub issue_ids: Vec<DiagnosticId>,
    pub timestamps_ms: Vec<i64>,
    pub occurrences: Vec<DiagnosticOccurrence>,
}

impl DiagnosticGroup {
    pub fn key(&self) -> DiagnosticGroupKey {
        DiagnosticGroupKey {
            code: self.code.clone(),
            track_id: self.track_id,
            stream_label: self.stream_label.clone(),
        }
    }
}

pub fn format_duration_range_ms(min_ms: Option<i64>, max_ms: Option<i64>) -> Option<String> {
    match (min_ms, max_ms) {
        (Some(min), Some(max)) if min == max => Some(format!("{max} ms")),
        (Some(min), Some(max)) => Some(format!("{min}–{max} ms")),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TrackKind {
    Video,
    Audio,
    Script,
    Signaling,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TrackFlags {
    pub raw: u32,
    pub enabled: bool,
    pub in_movie: bool,
    pub in_preview: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TrackCapabilityReason {
    Encrypted {
        sample_entry: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        original_format: Option<String>,
    },
    UnknownHandler {
        handler: String,
    },
    EmptySampleDescription,
    UnsupportedEsdsObjectType {
        object_type_indication: u8,
    },
    UnsupportedSampleEntry {
        fourcc: String,
    },
    UnsupportedEssentialGroup {
        grouping_type: String,
    },
    HandlerSampleEntryMismatch {
        handler: String,
        sample_entry: String,
    },
    InvalidDecoderConfig {
        code: String,
    },
    /// A systems layer declares a stream_type that the adapter cannot demux.
    UnsupportedElementaryStream {
        stream_type: u8,
    },
    /// No current declaration or verified in-band codec evidence.
    UnidentifiedElementaryStream,
    SkippedByPlaybackSelection,
    EmptyTrack,
    NoMediaFragmentsYet,
    NoPreviewDecoder {
        codec: CodecKind,
    },
    /// The provider owns its constraint and its stable report fields.
    #[serde(untagged)]
    PreviewLimit(PreviewLimit),
}

/// A codec can explain a configuration restriction without extending the
/// session model. Keep the machine-readable attributes in the track report.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PreviewLimit {
    kind: crate::Key,
    #[serde(flatten)]
    fields: std::collections::BTreeMap<crate::Key, u32>,
    #[serde(skip)]
    summary: String,
}

impl PreviewLimit {
    pub fn new(kind: crate::Key, summary: impl Into<String>) -> Self {
        Self {
            kind,
            fields: Default::default(),
            summary: summary.into(),
        }
    }
    pub fn with_field(mut self, key: crate::Key, value: u32) -> Self {
        self.fields.insert(key, value);
        self
    }
    pub fn kind(&self) -> crate::Key {
        self.kind
    }
    pub fn fields(&self) -> impl Iterator<Item = (crate::Key, u32)> + '_ {
        self.fields.iter().map(|(k, v)| (*k, *v))
    }
}

impl TrackCapabilityReason {
    pub fn summary(&self) -> String {
        match self {
            Self::Encrypted {
                sample_entry,
                original_format: Some(orig),
            } => format!("Encrypted ({sample_entry}, original {orig})"),
            Self::Encrypted {
                sample_entry,
                original_format: None,
            } => format!("Encrypted ({sample_entry})"),
            Self::UnknownHandler { handler } => format!("Unsupported handler {handler}"),
            Self::EmptySampleDescription => "Empty sample description (stsd)".to_owned(),
            Self::UnsupportedEsdsObjectType {
                object_type_indication,
            } => format!("Unsupported esds OTI 0x{object_type_indication:02X}"),
            Self::UnsupportedSampleEntry { fourcc } => {
                format!("Unsupported sample entry {fourcc}")
            }
            Self::UnsupportedEssentialGroup { grouping_type } => {
                format!("Unsupported essential sample group {grouping_type}")
            }
            Self::HandlerSampleEntryMismatch {
                handler,
                sample_entry,
            } => format!("Handler {handler} mismatches sample entry {sample_entry}"),
            Self::InvalidDecoderConfig { code } => {
                format!("Invalid decoder configuration ({code})")
            }
            Self::UnsupportedElementaryStream { stream_type } => {
                format!("Unsupported elementary stream type 0x{stream_type:02X}")
            }
            Self::UnidentifiedElementaryStream => "Unidentified elementary stream".to_owned(),
            Self::SkippedByPlaybackSelection => "Skipped by playback selection".to_owned(),
            Self::EmptyTrack => "No samples declared".to_owned(),
            Self::NoMediaFragmentsYet => "Init only; no media fragments yet".to_owned(),
            Self::NoPreviewDecoder { codec } => {
                format!("No preview decoder for {}", codec.short_name())
            }
            Self::PreviewLimit(limit) if limit.summary.is_empty() => limit.kind.to_string(),
            Self::PreviewLimit(limit) => limit.summary.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackCapabilities {
    pub discovered: bool,
    /// The adapter can demux this description, independently of track selection.
    pub demux_supported: bool,
    /// At least one media sample was indexed. Configuration records do not count.
    pub indexed: bool,
    pub syntax_inspectable: bool,
    /// All indexed descriptions meet this input bundle's preview constraints.
    /// A host must also install a provider. Individual samples can still fail.
    pub preview_compatible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<TrackCapabilityReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackContainerInfo {
    pub handler_fourcc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handler_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_entry_fourcc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub esds_object_type_indication: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flags: Option<TrackFlags>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alternate_group: Option<i16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_duration_ticks: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_sample_count: Option<u64>,
    pub encrypted: bool,
    pub capabilities: TrackCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trak_byte_range: Option<Range<usize>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stsd_byte_range: Option<Range<usize>>,
}

impl TrackContainerInfo {
    pub fn describe_details(&self, indexed_samples: usize) -> String {
        let mut parts = vec![format!("handler={}", self.handler_fourcc)];
        if let Some(entry) = &self.sample_entry_fourcc {
            parts.push(format!("entry={entry}"));
        }
        if let Some(oti) = self.esds_object_type_indication {
            parts.push(format!("oti=0x{oti:02X}"));
        }
        if let Some(lang) = &self.language {
            parts.push(format!("lang={lang}"));
        }
        if let Some(flags) = self.flags
            && !flags.enabled
        {
            parts.push("disabled".to_owned());
        }
        if let Some(group) = self.alternate_group
            && group != 0
        {
            parts.push(format!("alt_group={group}"));
        }
        if self.encrypted {
            parts.push("encrypted".to_owned());
        }
        parts.push(format!("indexed={indexed_samples}"));
        if let Some(declared) = self.declared_sample_count {
            parts.push(format!("declared={declared}"));
        }
        let status = if self.capabilities.indexed {
            "indexed"
        } else if self.capabilities.syntax_inspectable {
            "syntax_only"
        } else {
            "discovered"
        };
        parts.push(format!("status={status}"));
        for (key, supported) in [
            ("demux", self.capabilities.demux_supported),
            ("preview_config", self.capabilities.preview_compatible),
        ] {
            let value = if supported {
                "supported"
            } else {
                "unsupported"
            };
            parts.push(format!("{key}={value}"));
        }
        if let Some(reason) = &self.capabilities.reason {
            parts.push(format!("reason={}", reason.summary()));
        }
        parts.join(", ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct KnownCodec {
    id: crate::CodecId,
    /// A linked provider may add a display name. Report readers with no such
    /// provider can always show the stable ID without a codec name table.
    #[serde(skip)]
    label: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CodecKind {
    Unknown(String),
    #[serde(untagged)]
    Known(KnownCodec),
}

impl CodecKind {
    pub const fn known(id: crate::CodecId, label: &'static str) -> Self {
        Self::Known(KnownCodec {
            id,
            label: Some(label),
        })
    }
    pub fn id(&self) -> Option<crate::CodecId> {
        match self {
            Self::Known(known) => Some(known.id),
            Self::Unknown(_) => None,
        }
    }
    pub fn short_name(&self) -> &str {
        match self {
            Self::Known(known) => known.label.unwrap_or_else(|| known.id.0.as_str()),
            Self::Unknown(name) => name.as_str(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaTrack {
    pub id: TrackId,
    pub kind: TrackKind,
    pub codec: CodecKind,
    pub label: String,
    pub timescale: u32,
    #[serde(skip)]
    pub decoder_config: Option<Bytes>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_track_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub init_packet: Option<PacketId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_info: Option<TrackContainerInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FrameKind {
    /// A bounded source record without an established picture or audio packet.
    Unit,
    VideoKey,
    VideoDelta,
    Audio,
    Config,
    Script,
    Signaling,
}

impl FrameKind {
    #[inline]
    pub const fn short_badge(self) -> &'static str {
        match self {
            Self::VideoKey => "KEY",
            Self::VideoDelta => "P/B",
            Self::Audio => "AUD",
            Self::Config => "CFG",
            Self::Script => "META",
            Self::Signaling => "SIG",
            Self::Unit => "UNIT",
        }
    }

    #[inline]
    pub const fn filter_name(self) -> &'static str {
        match self {
            Self::VideoKey => "key",
            Self::VideoDelta => "delta",
            Self::Audio => "audio",
            Self::Config => "config",
            Self::Script => "script",
            Self::Signaling => "signaling",
            Self::Unit => "unit",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InspectTarget {
    Schema(crate::Key),
    RawBytes,
}

impl InspectTarget {
    pub const fn named(id: &'static str) -> Self {
        Self::Schema(crate::Key::literal(id))
    }
}

/// A schema is open-ended. Only the storage shape of its compact selector
/// is shared. Tag numbers are interpreted by the owning analyzer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubUnitKind {
    Named(crate::Key),
    Tagged {
        schema: crate::Key,
        code: u8,
    },
    Packet {
        schema: crate::Key,
        seq: u16,
        pt: u8,
    },
    RawPayload,
}

impl SubUnitKind {
    pub const fn named(id: &'static str) -> Self {
        Self::Named(crate::Key::literal(id))
    }
}

/// Inner codec/protocol structure nested inside a [`MediaFrame`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubUnit {
    pub id: SubUnitId,
    pub frame_id: FrameId,
    pub kind: SubUnitKind,
    pub label: String,
    pub byte_range: Range<usize>,
    pub inspect_target: InspectTarget,
}

/// Primary time-ordered media or signaling unit displayed in Timeline, List, and Canvas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaFrame {
    pub id: FrameId,
    pub track_id: TrackId,
    pub index: usize,
    pub kind: FrameKind,
    pub codec: CodecKind,
    pub dts_ms: i64,
    pub pts_ms: i64,
    pub cts_ms: i64,
    pub duration_ms: Option<i64>,
    pub byte_range: Range<usize>,
    pub payload_range: Range<usize>,
    pub gop_index: u32,
    pub sub_units: Vec<SubUnitId>,
    pub packet_ids: Vec<PacketId>,
    pub is_corrupted: bool,
    pub is_error_propagated: bool,
    pub summary: String,
}

/// Time-axis unit domain for aligning packets, frames, and signaling across capture layers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ClockDomain {
    ArrivalMicros,
    RtpClock { clock_rate: u32 },
    MediaPts { timescale: u32 },
    FrameIndex,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PacketRecord {
    pub id: PacketId,
    pub index: usize,
    pub arrival_us: i64,
    pub protocol: String,
    pub seq: Option<u32>,
    pub byte_range: Range<usize>,
    pub frame_id: Option<FrameId>,
    #[serde(default)]
    pub extra_frame_ids: Vec<FrameId>,
    pub inspect_target: InspectTarget,
    pub summary: String,
}

impl PacketRecord {
    /// Iterate over all [`FrameId`]s mapped to this transport packet (1:N aggregation + N:1 fragmentation).
    pub fn all_frame_ids(&self) -> impl Iterator<Item = FrameId> + '_ {
        self.frame_id
            .into_iter()
            .chain(self.extra_frame_ids.iter().copied())
    }
}

/// What can be shown from a captured record without knowing its protocol.
/// Framing bytes are independent of the media payload and of source offsets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WireLayout {
    Text,
    Framed { header_suffix: &'static str },
    Payload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WirePart {
    pub protocol: &'static str,
    pub label: &'static str,
    pub target: InspectTarget,
    pub direction: crate::WireDirection,
    pub layout: WireLayout,
}
impl WirePart {
    pub fn payload_kind(&self, bytes: &[u8]) -> crate::PayloadKind {
        if self.layout == WireLayout::Text
            && std::str::from_utf8(bytes).is_ok_and(|text| !text.trim().is_empty())
        {
            crate::PayloadKind::TextUtf8
        } else {
            crate::PayloadKind::Binary
        }
    }
}

/// A contiguous part of one captured record consumed by the media reader.
/// A peer can send bytes outside the requested span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireMediaMapping {
    pub wire_start: usize,
    pub source: Range<usize>,
}

/// Local wire bytes can contain credentials. Do not put them into session
/// reports, debug logs or the reconstructed media source.
#[derive(Clone, PartialEq, Eq)]
pub struct WireRecord {
    pub kind: &'static WirePart,
    /// Optional sequence within the enclosing message, independent of TransportId.
    pub chunk_number: Option<usize>,
    pub bytes: Bytes,
    /// Available payload in local wire coordinates, excluding all chunk framing.
    pub data_range: Range<usize>,
    /// Ordered, disjoint in both domains. One HTTP read can span two boxes
    /// completed on either side of a box from another response.
    pub media: Vec<WireMediaMapping>,
}

impl WireRecord {
    fn local_range(&self, mapping: &WireMediaMapping) -> Option<Range<usize>> {
        let end = mapping.wire_start.checked_add(mapping.source.len())?;
        (!mapping.source.is_empty()
            && self.data_range.start <= mapping.wire_start
            && end <= self.data_range.end
            && self.data_range.end <= self.bytes.len())
        .then_some(mapping.wire_start..end)
    }

    /// Validated extents in local wire and media coordinates respectively.
    pub fn media_spans(&self) -> impl Iterator<Item = (Range<usize>, Range<usize>)> + '_ {
        self.media
            .iter()
            .filter_map(|m| Some((self.local_range(m)?, m.source.clone())))
    }

    /// A single range exists only if all mapped bytes are contiguous.
    pub fn media_range(&self) -> Option<Range<usize>> {
        let [mapping] = self.media.as_slice() else {
            return None;
        };
        self.local_range(mapping)?;
        Some(mapping.source.clone())
    }

    fn mapping_at(&self, local: usize) -> Option<&WireMediaMapping> {
        let i = self.media.partition_point(|m| m.wire_start <= local);
        let mapping = self.media.get(i.checked_sub(1)?)?;
        self.local_range(mapping)?
            .contains(&local)
            .then_some(mapping)
    }

    pub fn media_offset(&self, local: usize) -> Option<usize> {
        let m = self.mapping_at(local)?;
        Some(m.source.start + (local - m.wire_start))
    }

    /// A field may only be projected contiguously within one mapping.
    pub fn media_slice(&self, local: Range<usize>) -> Option<Range<usize>> {
        let m = self.mapping_at(local.start)?;
        let start = m.source.start + (local.start - m.wire_start);
        let end = start.checked_add(local.len())?;
        (!local.is_empty() && end <= m.source.end).then_some(start..end)
    }

    pub(crate) fn local_offset(&self, media: usize) -> Option<usize> {
        let i = self.media.partition_point(|m| m.source.end <= media);
        let m = self.media.get(i)?;
        self.local_range(m)?;
        m.source
            .contains(&media)
            .then(|| m.wire_start + (media - m.source.start))
    }

    pub fn packet_overlap(&self, packet: &PacketRecord) -> Option<Range<usize>> {
        let i = self
            .media
            .partition_point(|m| m.source.end <= packet.byte_range.start);
        let m = self.media.get(i)?;
        let local = self.local_range(m)?;
        let start = m.source.start.max(packet.byte_range.start);
        let end = m.source.end.min(packet.byte_range.end);
        (start < end).then(|| {
            (local.start + (start - m.source.start))..(local.start + (end - m.source.start))
        })
    }
}

impl std::fmt::Debug for WireRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WireRecord")
            .field("kind", &self.kind)
            .field("chunk_number", &self.chunk_number)
            .field("len", &self.bytes.len())
            .finish()
    }
}

/// A connection event or a captured wire record, independent of protocol signaling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportEvent {
    pub id: TransportId,
    pub index: usize,
    pub timestamp_us: i64,
    pub direction: String,
    pub protocol: String,
    pub summary: String,
    /// Source offsets only. Wire records use their own local byte coordinates.
    pub byte_range: Range<usize>,
    pub inspect_target: InspectTarget,
    #[serde(skip)]
    pub wire: Option<WireRecord>,
}

impl TransportEvent {
    /// Wire bytes include framing and live in the record's local coordinates.
    /// An empty source range alone does not mean the wire bytes are missing.
    pub fn wire_len(&self) -> Option<usize> {
        match &self.wire {
            Some(record) => Some(record.bytes.len()),
            None if !self.byte_range.is_empty() => Some(self.byte_range.len()),
            None => None,
        }
    }

    pub fn no_bytes_reason(&self) -> Option<&'static str> {
        if self.wire_len().is_some() {
            return None;
        }
        Some("Connection metadata only. No packet bytes are attached to this event.")
    }
}

/// The capture driver decides which evidence may be retained. A display
/// label cannot authorize reading a control message or a transcript.
#[derive(Default, Clone, PartialEq, Eq)]
pub enum SignalingEvidence {
    #[default]
    Metadata,
    Withheld,
    Redacted(String),
    /// Same-length binary projection with sensitive octets masked.
    RedactedFrame(Bytes),
}
impl std::fmt::Debug for SignalingEvidence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Metadata => "Metadata",
            Self::Withheld => "Withheld",
            Self::Redacted(_) => "Redacted",
            Self::RedactedFrame(_) => "RedactedFrame",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalingEvent {
    pub id: SignalingId,
    pub index: usize,
    pub timestamp_us: i64,
    pub direction: String,
    pub protocol: String,
    pub summary: String,
    pub byte_range: Range<usize>,
    pub frame_id: Option<FrameId>,
    pub inspect_target: InspectTarget,
    /// Never duplicate file, manifest or handshake contents in this record.
    #[serde(skip)]
    pub evidence: SignalingEvidence,
}

impl SignalingEvent {
    pub fn redacted_frame(&self) -> Option<&Bytes> {
        match &self.evidence {
            SignalingEvidence::RedactedFrame(bytes)
                if self.byte_range.is_empty() && !bytes.is_empty() =>
            {
                Some(bytes)
            }
            _ => None,
        }
    }

    /// A nonempty source range takes precedence over a local transcript.
    pub fn redacted_transcript(&self) -> Option<&str> {
        match &self.evidence {
            SignalingEvidence::Redacted(text) if self.byte_range.is_empty() && !text.is_empty() => {
                Some(text)
            }
            _ => None,
        }
    }

    pub fn no_bytes_reason(&self) -> Option<&'static str> {
        if !self.byte_range.is_empty()
            || self.redacted_transcript().is_some()
            || self.redacted_frame().is_some()
        {
            return None;
        }
        Some(match self.evidence {
            SignalingEvidence::Withheld
            | SignalingEvidence::Redacted(_)
            | SignalingEvidence::RedactedFrame(_) => {
                "Summary only. Message bytes were omitted to protect credentials and stream keys."
            }
            SignalingEvidence::Metadata => {
                "Metadata only. No message bytes were captured for this event."
            }
        })
    }
}

/// Descriptive keyframe-interval statistics for one video track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackGopStats {
    pub keyframe_count: usize,
    pub interval_count: usize,
    pub min_interval_ms: Option<i64>,
    pub max_interval_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionSummary {
    /// Reader identity retained for consumers of file-format reports.
    pub format: InputFormat,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_source: Option<crate::LiveSource>,
    pub total_bytes: usize,
    pub duration_ms: i64,
    pub frame_count: usize,
    pub keyframe_count: usize,
    pub packet_count: usize,
    pub error_count: usize,
    pub warning_count: usize,
    #[serde(default)]
    pub info_count: usize,
}

impl SessionSummary {
    /// Show the selected live protocol even for a stopped or failed capture.
    /// An unidentified offline input keeps its original format label.
    pub fn source_label(&self) -> std::borrow::Cow<'static, str> {
        let Some(source) = self.live_source else {
            return self.format.short_label().into();
        };
        let mut label = format!("{} · {}", source.protocol.label(), source.transport.label());
        if let Some(container) = source.container {
            label.push_str(" · ");
            label.push_str(container.short_label());
        }
        label.into()
    }

    #[inline]
    pub const fn actionable_count(&self) -> usize {
        self.error_count + self.warning_count
    }

    #[inline]
    pub const fn diagnostic_count(&self) -> usize {
        self.error_count + self.warning_count + self.info_count
    }
}

/// Complete analyzed stream session combining the immutable mmap [`ByteSource`] with indexed
/// multi-layer timelines, lineage links, and Stream Doctor diagnostics.
#[derive(Debug, Clone)]
pub struct AnalysisSession {
    pub source_id: SourceId,
    pub revision: u64,
    // Only the builder can certify an append. Changing the public revision
    // number alone must never extend the decoder's cache lifetime.
    pub(crate) stable_revisions: Range<u64>,
    pub origin: SessionOrigin,
    /// Only a live collector can supply admission and termination evidence.
    pub capture: Option<crate::CaptureBoundary>,
    /// Only capture timestamps are arrival measurements. File demuxers may
    /// populate packet time from the media clock for ordering.
    pub has_packet_arrivals: bool,
    pub(crate) frame_times: imbl::HashMap<FrameId, FrameTime>,
    pub(crate) queries: Arc<dyn SessionQueries>,
    pub source: ByteSource,
    pub name: String,
    pub format: InputFormat,
    pub container_header_range: Option<Range<usize>>,
    pub tracks: Vec<MediaTrack>,
    pub frames: SnapshotVec<MediaFrame>,
    pub sub_units: SnapshotVec<SubUnit>,
    pub packets: SnapshotVec<PacketRecord>,
    pub transport: SnapshotVec<TransportEvent>,
    pub signaling: SnapshotVec<SignalingEvent>,
    pub diagnostics: SnapshotVec<DiagnosticIssue>,
    pub summary: SessionSummary,
}

impl AnalysisSession {
    /// The immediately preceding revision when previously published records,
    /// their issue links and track metadata are unchanged. Compare source IDs too.
    pub fn append_base_revision(&self) -> Option<u64> {
        self.revision
            .checked_sub(1)
            .filter(|&r| self.extends_revision(r))
    }

    /// True if all snapshots since this earlier revision preserved their prefix.
    /// The caller must also match the source ID. Replays start a new chain.
    pub fn extends_revision(&self, revision: u64) -> bool {
        self.revision == self.stable_revisions.end && self.stable_revisions.contains(&revision)
    }

    pub fn with_origin(mut self, origin: SessionOrigin) -> Self {
        self.origin = origin;
        self
    }

    #[inline]
    pub fn track(&self, id: TrackId) -> Option<&MediaTrack> {
        self.tracks.get(id.0 as usize)
    }

    #[inline]
    pub fn frame(&self, id: FrameId) -> Option<&MediaFrame> {
        self.frames.get(id.0 as usize)
    }

    #[inline]
    pub fn sub_unit(&self, id: SubUnitId) -> Option<&SubUnit> {
        self.sub_units.get(id.0 as usize)
    }

    #[inline]
    pub fn packet(&self, id: PacketId) -> Option<&PacketRecord> {
        self.packets.get(id.0 as usize)
    }

    #[inline]
    pub fn transport_event(&self, id: TransportId) -> Option<&TransportEvent> {
        self.transport.get(id.0 as usize)
    }

    pub fn supports_wire_mapping(&self) -> bool {
        self.queries().maps_transport_bytes(self.origin)
    }

    /// An explicit metadata link takes precedence over disjoint wire overlaps.
    /// Later chunks can complete additional packets in a newer snapshot.
    pub fn transport_packet_ranges(
        &self,
        id: TransportId,
    ) -> impl Iterator<Item = Range<usize>> + '_ {
        let linked = self
            .queries()
            .related_packet(id)
            .and_then(|id| self.packet(id))
            .map(|p| p.index..p.index + 1);
        let wire = self
            .transport_event(id)
            .and_then(|event| event.wire.as_ref())
            .filter(|_| linked.is_none() && self.supports_wire_mapping());
        linked.into_iter().chain(
            wire.into_iter()
                .flat_map(WireRecord::media_spans)
                .filter_map(|(_, range)| {
                    let first = self
                        .packets
                        .partition_point(|p| p.byte_range.end <= range.start);
                    let end = self
                        .packets
                        .partition_point(|p| p.byte_range.start < range.end);
                    (first < end).then_some(first..end)
                }),
        )
    }

    /// Resolve a picked wire byte to a complete tag or box. Framing, the FLV
    /// preamble, PreviousTagSize fields and incomplete tags have no packet.
    pub fn transport_packet_at(
        &self,
        id: TransportId,
        local_offset: usize,
    ) -> Option<&PacketRecord> {
        if !self.supports_wire_mapping() {
            return None;
        }
        let wire = self.transport_event(id)?.wire.as_ref()?;
        let media = wire.media_offset(local_offset)?;
        let index = self
            .packets
            .partition_point(|packet| packet.byte_range.end <= media);
        let packet = self
            .packets
            .get(index)
            .filter(|packet| packet.byte_range.contains(&media))?;
        self.verified_packet_overlap(wire, packet)?;
        Some(packet)
    }

    /// Reconstructed FLV may omit a tag rejected by the demuxer. Never
    /// attribute the next tag's fields to different bytes at the same offset.
    pub(crate) fn verified_packet_overlap(
        &self,
        wire: &WireRecord,
        packet: &PacketRecord,
    ) -> Option<Range<usize>> {
        let local = wire.packet_overlap(packet)?;
        let start = wire.media_offset(local.start)?;
        self.source
            .matches_at(start, wire.bytes.get(local.clone())?)
            .then_some(local)
    }

    pub fn transport_packets(&self, id: TransportId) -> impl Iterator<Item = &PacketRecord> {
        self.transport_packet_ranges(id)
            .flat_map(|range| self.packets.range(range))
    }

    #[inline]
    pub fn signaling_event(&self, id: SignalingId) -> Option<&SignalingEvent> {
        self.signaling.get(id.0 as usize)
    }

    /// Raw control messages stay local to the capture. The inspector borrows
    /// them from the selected event's original range, never a serialized copy.
    pub fn signaling_text(&self, id: SignalingId) -> Option<&str> {
        let event = self.signaling_event(id)?;
        if event.byte_range.is_empty() {
            return event.redacted_transcript();
        }
        if self.syntax_profile(event.inspect_target).payload == crate::PayloadKind::TextUtf8 {
            return std::str::from_utf8(self.source.slice(event.byte_range.clone()).ok()?).ok();
        }
        None
    }

    pub fn sub_units_of(&self, frame_id: FrameId) -> Vec<&SubUnit> {
        let Some(frame) = self.frame(frame_id) else {
            return Vec::new();
        };
        frame
            .sub_units
            .iter()
            .filter_map(|id| self.sub_unit(*id))
            .collect()
    }

    pub fn packets_of(&self, frame_id: FrameId) -> Vec<&PacketRecord> {
        let Some(frame) = self.frame(frame_id) else {
            return Vec::new();
        };
        frame
            .packet_ids
            .iter()
            .filter_map(|id| self.packets.get(id.0 as usize))
            .collect()
    }
}
