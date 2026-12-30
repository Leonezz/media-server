//! Bounded AV2 §7.3 temporal and frame unit assembly for Annex B streams.
//!
//! A delimiter starts an elementary-stream temporal unit. A format with a
//! normative implicit delimiter may instead supply one complete, bounded TU.
//! Neither the number of records nor their timestamps determine picture count. This layer
//! checks ordering, header dependencies and output signalling. The optional
//! output tracker retains order hints, never reference pixels or entropy state.

pub(crate) mod config;
mod metadata;
mod output;
mod selection;
mod unit;

pub use crate::frame::Av2Output;
pub use crate::ops::{Av2GlobalOperatingPoint, Av2LocalOperatingPoint, Av2OperatingPointLayerMap};
use crate::{
    errors::{Av2CodecError, Av2CodecResult},
    frame::{Av2Continuation, Av2FrameInfo},
    obu::{Av2Obu, Av2ObuBudget, Av2ObuHeader, Av2ObuStream, Av2ObuType},
    ops::{Av2OperatingPointColor, Av2OperatingPointScope},
    seq::Av2TileGrid,
};
pub use config::Av2FrameConfig;
pub use metadata::Av2MetadataSource;
pub use output::{Av2ImplicitOutputs, Av2OutputOrder, Av2PresentationAnchors};
pub use selection::{Av2OperatingPoint, Av2OperatingPointAssembler, Av2OperatingPointSelection};
use std::{ops::Range, sync::Arc};
use thiserror::Error;

/// A missing dependency or unsupported ordering is never a successfully emitted frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum Av2AssemblyError {
    #[error("expected a temporal delimiter")]
    MissingDelimiter,
    #[error("a delimiter is forbidden inside an externally delimited unit")]
    UnexpectedDelimiter,
    #[error("finish or discard the previous temporal unit before changing the input boundary")]
    PendingUnit,
    #[error("unsupported external parameter OBU type {0:?}")]
    UnsupportedExternalParameter(Av2ObuType),
    #[error("source extents overlap or overflow")]
    InvalidExtent,
    #[error("temporal unit exceeds its byte or record limit")]
    UnitLimit,
    #[error("parameter header exceeds its byte limit")]
    ParameterLimit,
    #[error("missing output for an embedded layer")]
    MissingOutput,
    #[error("invalid OBU order within temporal unit")]
    ObuOrder,
    #[error("invalid frame order within extended layer")]
    FrameOrder,
    #[error("non-increasing AV2 output order hint {hint} in embedded layer {mlayer}")]
    OutputOrder { mlayer: u8, hint: i32 },
    #[error("continuation has no matching first tile group")]
    OrphanContinuation,
    #[error("repeated frame header disagrees with the first group")]
    HeaderCopyMismatch,
    #[error("tile group exceeds or conflicts with the signalled tile grid")]
    TileRange,
    #[error("missing sequence header {0}")]
    MissingSequence(u8),
    #[error("missing multi-frame header {0}")]
    MissingMultiFrame(u8),
    #[error("no quantizer matrix is available for level {0}")]
    MissingQuantizationMatrix(u8),
    #[error("quantizer matrix level {0} was updated twice before the same frame")]
    DuplicateQuantizationMatrix(u8),
    #[error("an all-level quantizer matrix reset must be the first update before a frame")]
    QuantizationMatrixResetOrder,
    #[error("the current frame cannot reference the layer of quantizer matrix level {0}")]
    QuantizationMatrixLayer(u8),
    #[error("quantizer matrix level {0} does not match the active sequence's plane count")]
    QuantizationMatrixPlanes(u8),
    #[error("no film grain model is available for slot {0}")]
    MissingFilmGrain(u8),
    #[error("film grain slot {0} was updated twice before the same frame")]
    DuplicateFilmGrain(u8),
    #[error("the current frame cannot reference the layer of film grain slot {0}")]
    FilmGrainLayer(u8),
    #[error("film grain slot {0} has a different chroma format from the active sequence")]
    FilmGrainChroma(u8),
    #[error(
        "conflicting copies of an active sequence header or a sequence change without a closed-loop key frame"
    )]
    SequenceChange,
    #[error("content interpretation for embedded layer {0} was not established at random access")]
    MissingContent(u8),
    #[error(
        "conflicting content interpretation for embedded layer {0} in one coded video sequence"
    )]
    ContentChange(u8),
    #[error("AV2 display timing differs between embedded layers in one coded video sequence")]
    ContentTiming,
    #[error("external AV2 presentation properties require a single layer")]
    ExternalContentLayers,
    #[error(
        "external AV2 presentation properties cannot replace an existing content interpretation"
    )]
    ExternalContentConflict,
    #[error("multi-frame dimensions exceed the sequence limits")]
    MultiFrameSize,
    #[error("layer index or dependency conflicts with the sequence")]
    LayerDependency,
    #[error("layer configuration record {0} has not been resolved")]
    UnresolvedLayerConfig(u8),
    #[error("atlas segment {0} has not been resolved")]
    UnresolvedAtlas(u8),
    #[error("conflicting layer configuration records")]
    LayerConfigChange,
    #[error("multistream operation changed outside a permitted boundary")]
    MultistreamChange,
    #[error(
        "operating point {index} in set {id} violates a layer, key-frame or profile/level constraint"
    )]
    OperatingPoint { id: u8, index: u8 },
    #[error("operating point {index} in set {id} for X{x} is not active")]
    MissingOperatingPoint { x: u8, id: u8, index: u8 },
    #[error("operating point extraction requires consecutive source units and a decodable entry")]
    OperatingPointHistory,
    #[error("operating point extraction changed references or display hints")]
    OperatingPointDependency,
    #[error("operating point extraction requires a matching layer declaration")]
    OperatingPointLayers,
    #[error("invalid or inconsistent display crop")]
    InvalidCrop,
}

impl Av2AssemblyError {
    pub(crate) fn at(self, offset: usize) -> Av2CodecError {
        Av2CodecError::Assembly {
            offset,
            problem: self,
        }
    }
}

/// Location in the caller's original byte domain, including the Annex B length.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Av2LocatedObu {
    pub offset: usize,
    pub obu: Av2Obu,
}

impl Av2LocatedObu {
    pub fn range(&self) -> Range<usize> {
        self.offset..self.offset.saturating_add(self.obu.encoded_len())
    }
}

/// One frame-header decision. A show-existing instruction selects a previously
/// decoded picture and must not be counted as a new decode.
#[derive(Debug, Clone)]
pub struct Av2CodedFrame {
    step: Av2DecodeStep,
    header: Av2ObuHeader,
    indices: Range<usize>,
    info: Av2FrameInfo,
    /// §7.3.9.1 supplied keys precede this random access frame. Their
    /// pictures survive, but they do not define its OLK boundary.
    pub(crate) after_long_term_prefix: bool,
    pub(crate) output_transition: Option<crate::frame::OutputTransition>,
    config: Av2FrameConfig,
    quantization_matrices: crate::quantizer::Bindings,
    film_grain: Option<config::FilmGrainBinding>,
    layer_selection: Option<crate::lcr::Av2LayerSelection>,
    metadata: metadata::FrameMetadata,
    timings: Vec<Av2RemovalTimeBinding>,
    display_size: Option<(u32, u32)>,
    tile_grid: Option<Av2TileGrid>,
    continuations: Vec<(usize, Option<Av2Continuation>)>,
}

/// Timing OBU and the original operating-point declaration it selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av2RemovalTimeBinding {
    /// Index in the enclosing temporal unit.
    pub obu_index: usize,
    /// None for explicit per-layer timing independent of an operating point.
    pub operating_points: Option<crate::ops::Av2OperatingPointSetSource>,
}

impl Av2CodedFrame {
    /// §7.4.4. This leading picture is retained for inspection only.
    /// Other streams in the same temporal unit can still produce pictures.
    pub const fn is_discarded(&self) -> bool {
        matches!(self.step, Av2DecodeStep::DiscardLeading)
    }

    pub(crate) const fn starts_reconstruction(&self) -> bool {
        matches!(self.step, Av2DecodeStep::Restart)
    }

    /// Layer declarations selected at the active sequence header, with their original sources.
    pub fn layer_selection(&self) -> Option<&crate::lcr::Av2LayerSelection> {
        self.layer_selection.as_ref()
    }

    /// Buffer removal timings in OBU order. An output frame can have
    /// several bindings. A non-output frame can have at most one.
    pub fn removal_timings(&self) -> &[Av2RemovalTimeBinding] {
        &self.timings
    }

    pub const fn header(&self) -> Av2ObuHeader {
        self.header
    }

    /// §7.6 decoder context within this coded multistream video sequence.
    /// An MSDO can reassign the on-wire X identifiers at a random access
    /// point. Its sub-stream indices, including absent streams, stay stable.
    pub fn stream_id(&self) -> u8 {
        let x = self.header.xlayer_id();
        self.layer_selection().map_or(x, |s| s.stream_id(x))
    }

    /// Indices in the owning TU from first frame-bearing OBU through the last
    /// continuation, including any interleaved padding. Source ranges stay separate.
    pub fn obu_range(&self) -> Range<usize> {
        self.indices.clone()
    }
    pub const fn config(&self) -> &Av2FrameConfig {
        &self.config
    }
    pub const fn info(&self) -> &Av2FrameInfo {
        &self.info
    }
    pub const fn output(&self) -> Av2Output {
        self.info.output()
    }
    fn has_output(&self) -> bool {
        !self.is_discarded() && self.output() != Av2Output::NotOutput
    }
    /// Known fixed grid. A grid alone is not proof of tile data completeness.
    pub const fn tile_grid(&self) -> Option<Av2TileGrid> {
        self.tile_grid
    }
    /// TU indices and continuation ranges, including copied headers and
    /// frame-dependent grids. See `info().tile_groups` for each tile's bytes.
    pub fn continuations(&self) -> &[(usize, Option<Av2Continuation>)] {
        &self.continuations
    }
    /// Cropped output size in luma samples, when independent of decoder state.
    pub const fn display_size(&self) -> Option<(u32, u32)> {
        self.display_size
    }
}

/// §7.4 random-access signalling, independent of tile or decoder validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Av2RandomAccess {
    /// Every active extended layer starts with a CLK and has its required
    /// headers available in this TU or externally (§§7.3.8.1, 7.4.6).
    Closed,
    /// OLK or RAS can require long-term reference pictures and leading-frame handling.
    OpenOrSwitch,
    /// A potential access point has dependencies beyond this assembler's evidence.
    RequiresContext,
    /// No random access point is signalled.
    NotSignalled,
}

/// Reconstruction at this assembly boundary. An open start is a local
/// decoder decision, never a closed entry for remuxing or GOP delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Av2DecodeStep {
    Restart,
    Continue,
    /// §7.4.4. These OBUs still belong to the physical bitstream.
    DiscardLeading,
}

/// A stable reconstruction position. A waiting-only unit leaves the
/// preceding position unchanged. Branching an assembler keeps subsequent
/// reconstruction instructions on different branches non-adjacent.
#[derive(Debug, Clone, Default)]
pub struct Av2AssemblyPosition(Arc<Option<crate::lcr::MultistreamConfig>>);

impl PartialEq for Av2AssemblyPosition {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for Av2AssemblyPosition {}

/// One fully delimited and structurally assembled temporal unit.
#[derive(Debug, Clone)]
pub struct Av2TemporalUnit {
    previous: Option<Av2AssemblyPosition>,
    ends_previous_multistream: bool,
    waiting_xlayers: u32,
    position: Av2AssemblyPosition,
    obus: Vec<Av2LocatedObu>,
    frames: Vec<Av2CodedFrame>,
    operating_point_colors: Box<[Av2OperatingPointColor]>,
    encoded_len: usize,
    random_access: Av2RandomAccess,
    decode_step: Av2DecodeStep,
}

impl Av2TemporalUnit {
    /// The preceding coded multistream sequence ended before this unit.
    /// Pending outputs precede the new pictures, across all extended layers.
    pub fn ends_previous_multistream(&self) -> bool {
        self.ends_previous_multistream
    }

    /// §7.6. The first MSDO following a standalone sequence transfers
    /// histories from physical X labels to indices in this assignment.
    /// Subsequent relabellings keep those indices. A CMVS end instead
    /// invalidates all histories, including absent streams (§7.3.2).
    pub fn initial_stream_assignment(&self) -> Option<&crate::msdo::Av2Msdo> {
        self.assignment_after(self.previous.as_ref()?)
    }

    fn assignment_after(&self, previous: &Av2AssemblyPosition) -> Option<&crate::msdo::Av2Msdo> {
        if self.ends_previous_multistream() || previous.0.is_some() {
            return None;
        }
        self.frames.first()?.layer_selection()?.msdo()?.obu().msdo()
    }

    /// The current decoder context for an earlier stream in this chain.
    /// An unlisted physical X must never alias a new stream of the same
    /// numeric index. The caller must independently establish continuity.
    pub fn successor_stream_id(&self, previous: u8) -> Option<u8> {
        if self.ends_previous_multistream() {
            return None;
        }
        self.initial_stream_assignment()
            .map_or(Some(previous), |msdo| msdo.stream_index(previous))
    }

    pub fn position(&self) -> Av2AssemblyPosition {
        self.position.clone()
    }

    pub fn follows(&self, position: &Av2AssemblyPosition) -> bool {
        self.previous.as_ref() == Some(position)
    }

    pub fn obus(&self) -> &[Av2LocatedObu] {
        &self.obus
    }
    /// False for a unit whose boundary was supplied independently of Annex B.
    pub fn has_explicit_delimiter(&self) -> bool {
        self.obus
            .first()
            .is_some_and(|r| r.obu.header().obu_type == Av2ObuType::TemporalDelimiter)
    }
    /// Physical X IDs skipped in this TU while waiting for their own
    /// access point (§7.4.6). Their original OBUs remain in [Self::obus].
    pub const fn waiting_xlayers(&self) -> u32 {
        self.waiting_xlayers
    }

    /// Instructions for the streams that have started. During random
    /// access this can be empty. Such TUs still carry global declarations
    /// and must be replayed in order, but require no reconstruction.
    pub fn frames(&self) -> &[Av2CodedFrame] {
        &self.frames
    }
    /// Coded extended layer units in wire order (§§7.3.6–7.3.7). Each
    /// non-empty group addresses one logical stream, even after an MSDO
    /// changes its X identifier. An absent stream has no group here.
    pub fn extended_layers(&self) -> impl Iterator<Item = &[Av2CodedFrame]> {
        self.frames
            .chunk_by(|a, b| a.header.xlayer_id() == b.header.xlayer_id())
    }

    /// §7.3.1. Partial recordings can preserve multiple X layers without
    /// the common declaration required to deliver a complete multistream.
    pub fn has_multistream_declaration(&self) -> bool {
        !self.frames.is_empty()
            && self.frames.iter().all(|frame| {
                frame
                    .layer_selection()
                    .is_some_and(|s| s.msdo().is_some() || s.global().is_some())
            })
    }

    /// Active OPS colours after all declarations in this TU, for points
    /// targeting at least one of its extended layers. Sorted by declaring
    /// extended layer, OPS ID and point index. Use [`Av2OperatingPointColor::applies_to`]
    /// for a particular picture. An extracted TU exposes only the selected
    /// point's colour. Later updates cannot change the selection.
    pub fn operating_point_colors(&self) -> &[Av2OperatingPointColor] {
        &self.operating_point_colors
    }
    pub const fn encoded_len(&self) -> usize {
        self.encoded_len
    }
    pub const fn random_access(&self) -> Av2RandomAccess {
        self.random_access
    }
    /// The action at this boundary for a decoder following the assembler.
    /// A restart applies to the admitted streams only. Use
    /// [Self::random_access] for the whole TU and [Av2CodedFrame::is_discarded]
    /// for leading pictures of an admitted stream.
    pub const fn decode_step(&self) -> Av2DecodeStep {
        self.decode_step
    }

    /// Structural evidence for §7.4.3. Does not certify decodability.
    pub const fn is_closed_random_access(&self) -> bool {
        matches!(self.random_access, Av2RandomAccess::Closed)
    }
    /// Available only when every frame used the same sequence, MFH and content interpretation.
    pub fn config(&self) -> Option<&Av2FrameConfig> {
        let first = self.frames.first()?.config();
        self.frames
            .iter()
            .skip(1)
            .all(|f| first.same_decoder_config(f.config()))
            .then_some(first)
    }
    /// All output frames must have the same known, cropped dimensions.
    pub fn display_size(&self) -> Option<(u32, u32)> {
        let mut output = self.frames.iter().filter(|f| f.has_output());
        let first = output.next()?.display_size()?;
        output
            .all(|f| f.display_size() == Some(first))
            .then_some(first)
    }
    /// Conservative charge. Shared parameter snapshots count once per retaining frame.
    pub fn retained_heap_bytes(&self) -> usize {
        let records = self.obus.capacity() * size_of::<Av2LocatedObu>();
        let frames = self.frames.capacity() * size_of::<Av2CodedFrame>();
        let bytes = self
            .obus
            .iter()
            .map(|record| record.obu.retained_heap_bytes())
            .chain(
                self.operating_point_colors()
                    .iter()
                    .map(Av2OperatingPointColor::retained_heap_bytes),
            )
            .chain(self.frames.iter().map(|frame| {
                frame
                    .config
                    .retained_heap_bytes()
                    .saturating_add(frame.syntax_heap_bytes())
            }));
        let identities = (1 + usize::from(self.previous.is_some())) * 2 * size_of::<usize>();
        identities
            .saturating_add(size_of_val(self.operating_point_colors()))
            .saturating_add(bytes.fold(records.saturating_add(frames), usize::saturating_add))
    }
}

/// The OBU syntax budget excludes the original bytes. Assembly also
/// detaches physical metadata records to release large input allocations.
#[derive(Debug, Clone, Default)]
struct AssemblyBudget {
    syntax: Av2ObuBudget,
    metadata_bytes: usize,
}

impl AssemblyBudget {
    fn charge(&mut self, obu: &Av2Obu) -> Av2CodecResult<()> {
        let bytes = if obu.metadata().is_some() {
            config::definition_bytes(obu)
        } else {
            0
        };
        let max = Av2ObuStream::MAX_METADATA_HEAP_BYTES;
        if bytes > max - self.metadata_bytes {
            return Err(Av2CodecError::MetadataStorageLimit { max });
        }
        self.syntax.charge(obu)?;
        self.metadata_bytes += bytes;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Input {
    #[default]
    Complete,
    // Inspect pre-roll until the first access point or multistream evidence.
    // A parseable inter picture here cannot start a reference history.
    Recording,
    // §7.4.6 now governs access independently in every logical stream.
    RandomAccess,
}

impl Input {
    fn initial(self) -> Self {
        match self {
            Self::Complete => Self::Complete,
            Self::Recording | Self::RandomAccess => Self::Recording,
        }
    }
}

/// One elementary stream. Use a separate instance per independently ordered
/// input and call reset() on discontinuities or failures in the OBU decoder.
#[derive(Debug, Clone, Default)]
pub struct Av2TemporalAssembler {
    input: Input,
    last: Option<Av2AssemblyPosition>,
    // A waiting TU can change OPS without advancing the reconstruction position.
    last_has_frames: bool,
    pending: Vec<Av2LocatedObu>,
    encoded_len: usize,
    budget: AssemblyBudget,
    parameters: config::Parameters,
}

impl Av2TemporalAssembler {
    /// Local memory/latency policy, not bitstream conformance limits.
    pub const MAX_UNIT_BYTES: usize = 64 * 1024 * 1024;
    pub const MAX_UNIT_OBUS: usize = Av2ObuStream::MAX_OBUS as usize;
    pub const MAX_PARAMETER_BYTES: usize = 4096;
    /// All 15 levels can carry 3 × (64 + 32 + 32) signed 17-bit deltas each.
    /// Leave room for control flags, the Annex B envelope and trailing padding.
    pub const MAX_QUANTIZER_BYTES: usize = 16 * 1024;

    /// Start at a cut in a recording. In a multistream, wait for a CLK,
    /// OLK or RAS in each logical stream independently (§7.4.6), including
    /// across MSDO renumbering. Single-stream recordings retain inspectable
    /// pictures even when prior references are missing. Use [Self::default]
    /// for a complete bitstream.
    pub fn for_random_access() -> Self {
        Self {
            input: Input::Recording,
            ..Self::default()
        }
    }

    /// Discard pending input, history and external configuration. Preserve
    /// the choice of complete-bitstream or random-access assembly.
    pub fn reset(&mut self) {
        *self = Self {
            input: self.input.initial(),
            ..Self::default()
        };
    }

    /// Origins still reachable by a subsequent frame, including parameters
    /// restored on a new coded sequence. Offsets need not be unique.
    pub fn parameter_offsets(&self) -> impl Iterator<Item = usize> + '_ {
        self.parameters.offsets()
    }

    /// Query the most recently committed non-empty TU before the next commit.
    /// A different assembler history, failed input or a later waiting TU cannot
    /// supply its declarations. This includes all assembled frame instructions,
    /// even hidden or discarded leading frames, and excludes waiting streams.
    pub fn operating_point_scope(
        &self,
        unit: &Av2TemporalUnit,
    ) -> Option<Av2OperatingPointScope<'_>> {
        if unit.frames.is_empty()
            || !self.last_has_frames
            || self.last.as_ref() != Some(&unit.position)
        {
            return None;
        }
        Some(Av2OperatingPointScope::new(
            &self.parameters.operating_points,
            unit.frames.iter().map(Av2CodedFrame::header),
        ))
    }

    /// Replace the external high-level syntax, including quantizer matrices (§7.3.8).
    /// Formats must enforce their own restrictions, e.g. CI is forbidden in av2C.
    /// Global prefix metadata with explicit targeting may precede them.
    /// Unresolved external dependencies are rejected at their original offsets.
    /// The offset is the physical start of the first OBU's length prefix.
    /// Empty input selects in-band configuration. Replacing configuration
    /// drops all earlier history, including on an invalid replacement.
    /// A pending byte-stream TU must first be finished or explicitly reset.
    pub fn install_external_parameters(
        &mut self,
        first_obu_offset: usize,
        obus: &[Av2Obu],
    ) -> Av2CodecResult<()> {
        self.require_boundary(first_obu_offset)?;
        self.reset();
        let (records, _) = Self::external_records(first_obu_offset, obus.iter().cloned())?;
        self.parameters = config::Parameters::from_external(&records)?;
        Ok(())
    }

    /// Accept exactly one TU from a format that guarantees its boundary (§7.3.7).
    /// Never call this on arbitrary chunks or IVF records. No delimiter, clock
    /// or external parameter bytes are inserted into the returned unit.
    /// Failed units invalidate all in-band parameters. The explicitly installed
    /// external snapshot remains available until superseded or reset.
    pub fn assemble_external_unit(
        &mut self,
        first_obu_offset: usize,
        obus: Vec<Av2Obu>,
    ) -> Av2CodecResult<Av2TemporalUnit> {
        self.require_boundary(first_obu_offset)?;
        let result = Self::external_records(first_obu_offset, obus.into_iter()).and_then(
            |(records, bytes)| {
                if records.is_empty() {
                    return Err(Av2AssemblyError::MissingOutput.at(first_obu_offset));
                }
                self.assemble(records, bytes, None)
            },
        );
        self.commit(result)
    }

    fn assemble(
        &mut self,
        obus: Vec<Av2LocatedObu>,
        bytes: usize,
        extraction: Option<selection::Extraction<'_>>,
    ) -> Av2CodecResult<Av2TemporalUnit> {
        if self.input == Input::Recording && self.parameters.starts_access(&obus) {
            // A recording can begin with one or more inspectable TUs whose
            // references predate the cut. Do not import their parameter,
            // output or continuity state into a real random access point.
            if self.last.is_some() {
                self.discard_history();
            }
            self.input = Input::RandomAccess;
        }
        let unit = unit::assemble(
            obus,
            bytes,
            &mut self.parameters,
            self.input == Input::RandomAccess,
            extraction,
        )?;
        output::validate(&mut self.parameters, &unit)?;
        Ok(unit)
    }

    fn discard_history(&mut self) {
        self.input = self.input.initial();
        self.last = None;
        self.last_has_frames = false;
        self.parameters.discard_in_band();
    }

    fn commit(
        &mut self,
        result: Av2CodecResult<Av2TemporalUnit>,
    ) -> Av2CodecResult<Av2TemporalUnit> {
        match result {
            Ok(mut unit) => {
                self.parameters.commit_models();
                self.parameters.operating_points.commit_temporal_unit();
                self.parameters.commit_headers(&mut unit);
                // Configuration-only progress must not split a decoder's
                // reference chain or release an earlier implicit display.
                self.last_has_frames = !unit.frames.is_empty();
                if self.last_has_frames {
                    unit.previous = self.last.replace(unit.position());
                } else if let Some(last) = &self.last {
                    unit.previous = Some(last.clone());
                    unit.position = last.clone();
                }
                Ok(unit)
            }
            Err(error) => {
                self.discard_history();
                Err(error)
            }
        }
    }

    fn require_boundary(&self, offset: usize) -> Av2CodecResult<()> {
        if !self.pending.is_empty() {
            return Err(Av2AssemblyError::PendingUnit.at(offset));
        }
        Ok(())
    }

    /// Check the same count, encoded size and expanded syntax limits as
    /// assembly before cloning or serializing a projected list of OBUs.
    /// Error offsets are relative to that list in Annex B framing. This
    /// does not validate ordering, references or frame dependencies.
    pub fn validate_unit_size<'a>(
        obus: impl IntoIterator<Item = &'a Av2Obu>,
    ) -> Av2CodecResult<()> {
        let mut bytes = 0;
        let mut budget = AssemblyBudget::default();
        for (count, obu) in obus.into_iter().enumerate() {
            bytes += Self::checked_size(bytes, obu, count, bytes, &mut budget)?;
        }
        Ok(())
    }

    fn checked_size(
        offset: usize,
        obu: &Av2Obu,
        count: usize,
        bytes: usize,
        budget: &mut AssemblyBudget,
    ) -> Av2CodecResult<usize> {
        let len = obu.encoded_len();
        if offset.checked_add(len).is_none() {
            return Err(Av2AssemblyError::InvalidExtent.at(offset));
        }
        if count >= Self::MAX_UNIT_OBUS || len > Self::MAX_UNIT_BYTES - bytes {
            return Err(Av2AssemblyError::UnitLimit.at(offset));
        }
        if obu.header().obu_type == Av2ObuType::QuantizationMatrix
            && len > Self::MAX_QUANTIZER_BYTES
        {
            return Err(Av2AssemblyError::ParameterLimit.at(offset));
        }
        if matches!(
            obu.header().obu_type,
            Av2ObuType::SequenceHeader
                | Av2ObuType::MultiFrameHeader
                | Av2ObuType::Msdo
                | Av2ObuType::LayerConfigurationRecord
                | Av2ObuType::AtlasSegment
                | Av2ObuType::OperatingPointSet
                | Av2ObuType::FilmGrain
                | Av2ObuType::ContentInterpretation
        ) && len > Self::MAX_PARAMETER_BYTES
        {
            return Err(Av2AssemblyError::ParameterLimit.at(offset));
        }
        budget
            .charge(obu)
            .map_err(|_| Av2AssemblyError::UnitLimit.at(offset))?;
        Ok(len)
    }

    fn external_records(
        mut offset: usize,
        obus: impl ExactSizeIterator<Item = Av2Obu>,
    ) -> Av2CodecResult<(Vec<Av2LocatedObu>, usize)> {
        if obus.len() > Self::MAX_UNIT_OBUS {
            return Err(Av2AssemblyError::UnitLimit.at(offset));
        }
        let mut records = Vec::with_capacity(obus.len());
        let mut bytes = 0;
        let mut budget = AssemblyBudget::default();
        for obu in obus {
            if obu.header().obu_type == Av2ObuType::TemporalDelimiter {
                return Err(Av2AssemblyError::UnexpectedDelimiter.at(offset));
            }
            let len = Self::checked_size(offset, &obu, records.len(), bytes, &mut budget)?;
            records.push(Av2LocatedObu { offset, obu });
            offset += len;
            bytes += len;
        }
        Ok((records, bytes))
    }

    /// Offsets must not overlap inside a TU. Gaps, e.g. transport headers, are allowed.
    /// The next delimiter commits the prior unit and starts a fresh one even if
    /// the prior unit failed validation. A failure always drops stale parameters.
    pub fn push(&mut self, offset: usize, obu: Av2Obu) -> Av2CodecResult<Option<Av2TemporalUnit>> {
        let delim = obu.header().obu_type == Av2ObuType::TemporalDelimiter;
        let bounds = if self
            .pending
            .last()
            .is_some_and(|prev| prev.range().end > offset)
        {
            Err(Av2AssemblyError::InvalidExtent.at(offset))
        } else if !delim && self.pending.is_empty() {
            Err(Av2AssemblyError::MissingDelimiter.at(offset))
        } else if delim {
            Self::checked_size(offset, &obu, 0, 0, &mut AssemblyBudget::default())
        } else {
            Self::checked_size(
                offset,
                &obu,
                self.pending.len(),
                self.encoded_len,
                &mut self.budget,
            )
        };
        let len = bounds.inspect_err(|_| {
            self.discard_history();
            self.pending.clear();
            self.encoded_len = 0;
            self.budget = AssemblyBudget::default();
        })?;
        let previous = if delim { self.finish() } else { Ok(None) };
        self.encoded_len += len;
        self.pending.push(Av2LocatedObu { offset, obu });
        previous
    }

    /// Flush at EOF or an independently guaranteed TU boundary. An arbitrary
    /// IVF record or read boundary is not sufficient. Keep accepted parameters.
    pub fn finish(&mut self) -> Av2CodecResult<Option<Av2TemporalUnit>> {
        if self.pending.is_empty() {
            return Ok(None);
        }
        self.budget = AssemblyBudget::default();
        let records = std::mem::take(&mut self.pending);
        let bytes = std::mem::take(&mut self.encoded_len);
        let result = self.assemble(records, bytes, None);
        self.commit(result).map(Some)
    }

    /// Close a complete AV2 bitstream (§§7.1, 7.21.5). Commit the last
    /// byte-stream TU and validate every pending output timecode (§6.16.7),
    /// including those of layers absent from this TU. For external units
    /// this check still applies when there is no remaining TU to return.
    /// Use [`Self::finish`] for a cut recording or an ordinary TU boundary.
    pub fn finish_bitstream(mut self) -> Av2CodecResult<Option<Av2TemporalUnit>> {
        let unit = self.finish()?;
        self.parameters.validate_pending_outputs()?;
        Ok(unit)
    }
}
