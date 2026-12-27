//! Bounded AV2 §7.3 temporal and frame unit assembly for Annex B streams.
//!
//! A delimiter starts an elementary-stream temporal unit. A format with a
//! normative implicit delimiter may instead supply one complete, bounded TU.
//! Neither the number of records nor their timestamps determine picture count. This layer
//! checks ordering, header dependencies and output signalling. The optional
//! output tracker retains order hints, never reference pixels or entropy state.

mod config;
mod output;
mod unit;

pub use crate::frame::Av2Output;
use crate::{
    errors::{Av2CodecError, Av2CodecResult},
    frame::{Av2Continuation, Av2FrameInfo},
    metadata::MetadataBudget,
    obu::{Av2Obu, Av2ObuHeader, Av2ObuStream, Av2ObuType},
    seq::Av2TileGrid,
};
pub use config::Av2FrameConfig;
pub use output::{Av2ImplicitOutputs, Av2OutputOrder};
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
    #[error("invalid or inconsistent display crop")]
    InvalidCrop,
}

impl Av2AssemblyError {
    fn at(self, offset: usize) -> Av2CodecError {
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
    header: Av2ObuHeader,
    indices: Range<usize>,
    info: Av2FrameInfo,
    config: Av2FrameConfig,
    display_size: Option<(u32, u32)>,
    tile_grid: Option<Av2TileGrid>,
    continuations: Vec<(usize, Option<Av2Continuation>)>,
}

impl Av2CodedFrame {
    pub const fn header(&self) -> Av2ObuHeader {
        self.header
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
    /// Single-stream CLK with the sequence and any selected MFH in this TU
    /// or explicitly available through external means (§7.3.8.1).
    Closed,
    /// OLK or RAS can require long-term reference pictures and leading-frame handling.
    OpenOrSwitch,
    /// A potential access point has dependencies beyond this assembler's evidence.
    RequiresContext,
    /// No random access point is signalled.
    NotSignalled,
}

/// A stable identity for a committed unit. A clone of the assembler can
/// branch here, without making later units on different branches adjacent.
#[derive(Debug, Clone, Default)]
pub struct Av2AssemblyPosition(Arc<()>);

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
    position: Av2AssemblyPosition,
    obus: Vec<Av2LocatedObu>,
    frames: Vec<Av2CodedFrame>,
    encoded_len: usize,
    random_access: Av2RandomAccess,
}

impl Av2TemporalUnit {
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
    pub fn frames(&self) -> &[Av2CodedFrame] {
        &self.frames
    }
    pub const fn encoded_len(&self) -> usize {
        self.encoded_len
    }
    pub const fn random_access(&self) -> Av2RandomAccess {
        self.random_access
    }
    /// Structural evidence for §7.4.3. Does not certify tile coverage or decodability.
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
        let mut output = self
            .frames
            .iter()
            .filter(|f| f.output() != Av2Output::NotOutput);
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
            .chain(self.frames.iter().map(|frame| {
                frame
                    .config
                    .retained_heap_bytes()
                    .saturating_add(frame.syntax_heap_bytes())
            }));
        let identities = (1 + usize::from(self.previous.is_some())) * 2 * size_of::<usize>();
        identities.saturating_add(bytes.fold(records.saturating_add(frames), usize::saturating_add))
    }
}

/// One elementary stream. Use a separate instance per independently ordered
/// input and call reset() on discontinuities or failures in the OBU decoder.
#[derive(Debug, Clone, Default)]
pub struct Av2TemporalAssembler {
    last: Option<Av2AssemblyPosition>,
    pending: Vec<Av2LocatedObu>,
    encoded_len: usize,
    metadata: MetadataBudget,
    parameters: config::Parameters,
}

impl Av2TemporalAssembler {
    /// Local memory/latency policy, not bitstream conformance limits.
    pub const MAX_UNIT_BYTES: usize = 64 * 1024 * 1024;
    pub const MAX_UNIT_OBUS: usize = Av2ObuStream::MAX_OBUS as usize;
    pub const MAX_PARAMETER_BYTES: usize = 4096;

    /// Discard pending input, in-band history and all external configuration.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Origins still reachable by a subsequent frame, including parameters
    /// restored on a new coded sequence. Offsets need not be unique.
    pub fn parameter_offsets(&self) -> impl Iterator<Item = usize> + '_ {
        self.parameters.offsets()
    }

    /// Replace externally supplied sequence, multi-frame and content interpretation OBUs (§7.3.8).
    /// Formats must enforce their own restrictions, e.g. CI is forbidden in av2C.
    /// Global metadata cancellations may precede them. Other external OBUs
    /// with unresolved dependencies are rejected at their original offsets.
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
    /// external snapshot remains available until replaced or reset.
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
                unit::assemble(records, bytes, &mut self.parameters)
            },
        );
        self.commit(result)
    }

    fn commit(
        &mut self,
        result: Av2CodecResult<Av2TemporalUnit>,
    ) -> Av2CodecResult<Av2TemporalUnit> {
        match result {
            Ok(mut unit) => {
                unit.previous = self.last.replace(unit.position());
                Ok(unit)
            }
            Err(error) => {
                self.last = None;
                self.parameters.discard_in_band();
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

    fn checked_size(
        offset: usize,
        obu: &Av2Obu,
        count: usize,
        bytes: usize,
        metadata: &mut MetadataBudget,
    ) -> Av2CodecResult<usize> {
        let len = obu.encoded_len();
        if offset.checked_add(len).is_none() {
            return Err(Av2AssemblyError::InvalidExtent.at(offset));
        }
        if count >= Self::MAX_UNIT_OBUS || len > Self::MAX_UNIT_BYTES - bytes {
            return Err(Av2AssemblyError::UnitLimit.at(offset));
        }
        if matches!(
            obu.header().obu_type,
            Av2ObuType::SequenceHeader
                | Av2ObuType::MultiFrameHeader
                | Av2ObuType::ContentInterpretation
        ) && len > Self::MAX_PARAMETER_BYTES
        {
            return Err(Av2AssemblyError::ParameterLimit.at(offset));
        }
        metadata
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
        let mut metadata = MetadataBudget::default();
        for obu in obus {
            if obu.header().obu_type == Av2ObuType::TemporalDelimiter {
                return Err(Av2AssemblyError::UnexpectedDelimiter.at(offset));
            }
            let len = Self::checked_size(offset, &obu, records.len(), bytes, &mut metadata)?;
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
            Self::checked_size(offset, &obu, 0, 0, &mut MetadataBudget::default())
        } else {
            Self::checked_size(
                offset,
                &obu,
                self.pending.len(),
                self.encoded_len,
                &mut self.metadata,
            )
        };
        let len = bounds.inspect_err(|_| {
            self.last = None;
            self.pending.clear();
            self.encoded_len = 0;
            self.metadata = MetadataBudget::default();
            self.parameters.discard_in_band();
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
        self.metadata = MetadataBudget::default();
        let result = unit::assemble(
            std::mem::take(&mut self.pending),
            std::mem::take(&mut self.encoded_len),
            &mut self.parameters,
        );
        self.commit(result).map(Some)
    }
}
