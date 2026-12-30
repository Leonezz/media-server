pub mod analysis;
pub use analysis::{
    AnalysisEntity, AnalysisKey, AudioAnalyzer, AudioProperties, AudioTiming, RecordAnalysis,
    RecordContext, SampleDescription, SourceUnit, TrackAnalyzers, VideoAnalyzer, VideoColor,
    ViewDescriptor, ViewKind,
};
mod session;
pub use session::*;
mod context;
pub use context::{
    BoundState, DescriptionId, FramingIndex, LengthFailure, LengthFailures, StateBinding,
    StateChange, StateDecision, StateHistory, StateOrigin, StateVersion, WidthDeclaration,
};
mod capture;
pub use capture::{
    CaptureBoundary, CaptureDelivery, CaptureEnd, CaptureInput, CaptureLimit, CaptureLimits,
    CaptureRejection, CaptureTransport, CaptureUsage, LiveSource,
};
mod identity;
pub use identity::{CodecId, InvalidKey, Key};
mod index;
mod indexing;
pub use index::references::{
    DpbAction, DpbChange, DpbEntry, DpbMarking, DpbSlot, DpbTransition, FieldReferences,
    GeneratedReference, Mmco, PictureDetails, PictureReferences, RefMarking, ReferenceError,
    ReferenceLists, ReferenceSetEntry, ReferenceSource, ReferenceTarget, SliceKind,
    SliceReferences,
};
pub use index::{FrameTime, SourceSpan, WireDirection, WireSegment};
pub use index::{Navigation, RecordPolicy};
pub use indexing::{IndexObserver, IndexPhase, PairSelection, RecordingReader};
pub mod detect;
pub mod errors;
mod evidence;
pub use evidence::{
    Basis, EvidenceFields, EvidenceRole, Fact, FieldEvidence, FieldOccurrence, FieldResolution,
    FramingEvidence, InspectionEvidence, IssueInputs, LengthEvidence, MappingCoverage,
    PayloadShortfall, PrefixEvidence, RecordFingerprint,
};
pub mod export;
pub mod filter;
pub mod inspect;
pub mod lineage;
pub mod model;
pub mod presentation;
pub mod schema;
mod snapshot;
pub mod source;
pub mod tap_archive;
mod tap_unit;
pub use snapshot::SnapshotVec;
pub use tap_unit::{
    RtpUnitLinks, RtxBinding, RtxHeader, TapUnitBinding, TapUnitConflict, TapUnitKind,
};

pub use detect::{
    Clocks, ConfigurationUpdate, FormatProfile, InputFormat, LiveProtocol, RecordBoundary,
    RecordLayout, RecordSyntax,
};
pub use errors::{AnalyzerError, AnalyzerResult};
pub use export::{
    ExportCapability, ExportPlan, ExportRange, ExportRequest, ExportTarget, ExportTracks,
    export_doctor_json, export_doctor_markdown, export_sample_bytes,
};
pub use filter::{FilterExpr, FilterMode, QuickFilter};
pub use inspect::{
    CompositionClock, CoverageSummary, DecodeState, Expansion, ExpansionError, FieldExplanation,
    FieldMeasurement, InspectView, LengthRead, RecordRole, SyntaxProfile, UnitProfile, UnitRole,
    format_syntax_tree_text, format_view_text, inspect_lineage_node,
};
pub use lineage::{
    ByteBacking, EntityAnchor, LayerRole, LineageNode, LineageSlot, LineageStack, PayloadKind,
};
pub use model::{
    AnalysisSession, ClockDomain, CodecKind, ContainerProblem, DiagnosticEvidence, DiagnosticGroup,
    DiagnosticGroupKey, DiagnosticId, DiagnosticIssue, DiagnosticOccurrence, DiagnosticSeverity,
    FrameId, FrameKind, InspectTarget, MediaFrame, MediaTrack, PacketId, PacketRecord,
    SessionSummary, SignalingEvent, SignalingEvidence, SignalingId, SubUnit, SubUnitId,
    SubUnitKind, TrackCapabilities, TrackCapabilityReason, TrackContainerInfo, TrackFlags,
    TrackGopStats, TrackId, TrackKind, TransportEvent, TransportId, WireLayout, WireMediaMapping,
    WirePart, WireRecord, format_duration_range_ms,
};
pub use schema::{
    FieldCategory, FieldDescriptor, FieldRegistry, FieldSuggestion, FieldValue, FieldValueType,
};
pub use source::ByteSource;
