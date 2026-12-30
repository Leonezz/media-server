//! Sequence, multi-frame, matrix, grain and content lifetimes (§§6.12–14, 6.17.2, 7.3.6, 7.3.8).

use std::{collections::BTreeMap, sync::Arc};

use super::{Av2AssemblyError as Problem, Av2LocatedObu, metadata};
use crate::{
    content::{Av2Color, Av2ContentInterpretation},
    errors::Av2CodecResult,
    film_grain::{Av2FilmGrainModel, MAX_FILM_GRAIN},
    obu::{Av2Obu, Av2ObuHeader, Av2ObuType, GLOBAL_XLAYER_ID},
    quantizer::{Av2QuantizerMatrix, Bindings, MatrixState},
    seq::{Av2SequenceHeader, Av2SequenceHeaderPrefix},
};

/// A sample may have the same numeric offsets and bytes as its configuration
/// record. Keep provenance on the selected definition across layer snapshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    External,
    InBand,
}

#[derive(Debug)]
pub(crate) struct Definition {
    pub(crate) offset: usize,
    pub(crate) obu: Av2Obu,
    pub(crate) origin: Origin,
}

pub(crate) type Parameter = Arc<Definition>;

pub(crate) fn charge(p: &Parameter) -> usize {
    definition_bytes(&p.obu)
}

pub(super) fn definition_bytes(obu: &Av2Obu) -> usize {
    2 * size_of::<usize>() + size_of::<Definition>() + obu.retained_heap_bytes()
}

/// The model belongs to a frame, independently of the decoder configuration.
/// All slots supplied by one OBU share the same detached physical definition.
#[derive(Debug, Clone)]
pub(super) struct FilmGrainBinding(Parameter);

impl super::Av2CodedFrame {
    /// Referenced levels with a physical source, once each in ascending order.
    /// Includes explicit defaults and all-level resets. No synthetic origin is
    /// assigned to a built-in table or the matrix-disabled level 15.
    pub fn quantization_matrix_levels(&self) -> impl Iterator<Item = u8> + '_ {
        self.quantization_matrices.levels()
    }

    /// User-defined data at a referenced level (§7.14.4).
    pub fn quantization_matrix(&self, level: u8) -> Option<&Av2QuantizerMatrix> {
        self.quantization_matrix_obu(level)?
            .quantization_matrix()?
            .matrix(level)
    }

    /// The complete matrix OBU, which can define several levels.
    pub fn quantization_matrix_obu(&self, level: u8) -> Option<&Av2Obu> {
        Some(&self.quantization_matrices.get(level)?.obu)
    }

    /// Original offset of the selected OBU's Annex B length prefix.
    pub fn quantization_matrix_offset(&self, level: u8) -> Option<usize> {
        Some(self.quantization_matrices.get(level)?.offset)
    }

    /// True for definitions installed through external means (§7.3.8.9).
    pub fn quantization_matrix_is_external(&self, level: u8) -> bool {
        self.quantization_matrices
            .get(level)
            .is_some_and(|p| p.origin == Origin::External)
    }

    /// The model selected by this frame header, excluding the per-picture seed.
    pub fn film_grain(&self) -> Option<&Av2FilmGrainModel> {
        self.film_grain_obu()?
            .film_grain()?
            .model(self.info.fgm_id?)
    }

    /// Original OBU, including updates to slots other than the selected slot.
    pub fn film_grain_obu(&self) -> Option<&Av2Obu> {
        self.film_grain.as_ref().map(|binding| &binding.0.obu)
    }

    /// Physical start of the selected model's OBU length prefix.
    pub fn film_grain_offset(&self) -> Option<usize> {
        self.film_grain.as_ref().map(|binding| binding.0.offset)
    }

    pub fn film_grain_is_external(&self) -> bool {
        self.film_grain
            .as_ref()
            .is_some_and(|binding| binding.0.origin == Origin::External)
    }

    pub(super) fn film_grain_heap_bytes(&self) -> usize {
        self.film_grain
            .as_ref()
            .map_or(0, |binding| charge(&binding.0))
    }
}

#[derive(Debug, Clone)]
enum FrameContent {
    Obu(Parameter),
    Properties(Arc<Av2ContentInterpretation>),
}

impl super::Av2TemporalUnit {
    /// Apply a single layer's external presentation properties to this unit.
    /// There is no synthetic OBU, offset or change to the assembler's history.
    /// Existing declarations, including inherited CI, cannot be overwritten.
    pub fn with_external_content(
        mut self,
        value: Av2ContentInterpretation,
    ) -> Av2CodecResult<Self> {
        value.validate_external()?;
        if self.waiting_xlayers() != 0 {
            let waiting = self
                .obus
                .iter()
                .find(|o| self.waiting_xlayers() & (1 << o.obu.header().xlayer_id()) != 0)
                .expect("waiting layer has a frame");
            return Err(Problem::ExternalContentLayers.at(waiting.offset));
        }
        let first = self.frames[0].header;
        for frame in &self.frames {
            let h = frame.header;
            let offset = self.obus[frame.indices.start].offset;
            if h.xlayer_id() != first.xlayer_id()
                || h.mlayer_id() != first.mlayer_id()
                || frame.config.syntax().prefix.max_mlayer_id != 0
            {
                return Err(Problem::ExternalContentLayers.at(offset));
            }
            if frame.config.content.is_some() {
                return Err(Problem::ExternalContentConflict.at(offset));
            }
        }
        let value = Arc::new(value);
        for frame in &mut self.frames {
            frame.config.content = Some(FrameContent::Properties(value.clone()));
        }
        Ok(self)
    }
}

// §§5.2.3, 6.2.1, 7.3.6 compare sequence_header_obu(), excluding
// trailing_bits(). The validated stop bit fixes the last nonzero byte,
// so only whole zero bytes can differ after otherwise identical syntax.
fn parameter_payload(obu: &Av2Obu) -> &[u8] {
    let mut bytes: &[u8] = obu.payload();
    if obu.sequence_header().is_some() {
        while let Some(shorter) = bytes.strip_suffix(&[0]) {
            bytes = shorter;
        }
    }
    bytes
}

pub(crate) fn same_parameter(a: &Parameter, b: &Parameter) -> bool {
    Arc::ptr_eq(a, b)
        || (a.obu.header() == b.obu.header()
            && parameter_payload(&a.obu) == parameter_payload(&b.obu))
}

/// Ordered external declarations from §§7.3.6–7.3.7. The per-frame
/// prefix (including MFH, CI, QM and FGM) is resolved separately. Keep
/// even unreferenced entries here, since later frames can use them.
#[derive(Debug, Clone)]
struct ExternalHeaders {
    records: Vec<Parameter>,
    metadata_indices: Vec<usize>,
    heap_bytes: usize,
}

impl ExternalHeaders {
    fn new(records: Vec<Parameter>) -> Option<Arc<Self>> {
        if records.is_empty() {
            return None;
        }
        let metadata_indices: Vec<_> = records
            .iter()
            .enumerate()
            .filter_map(|(i, p)| p.obu.metadata().map(|_| i))
            .collect();
        let heap_bytes = 2 * size_of::<usize>()
            + size_of::<Self>()
            + records.capacity() * size_of::<Parameter>()
            + metadata_indices.capacity() * size_of::<usize>()
            + records.iter().map(charge).sum::<usize>();
        Some(Arc::new(Self {
            records,
            metadata_indices,
            heap_bytes,
        }))
    }

    fn metadata(&self) -> impl Iterator<Item = &Parameter> {
        self.metadata_indices.iter().map(|&i| &self.records[i])
    }

    fn capture(records: &[Av2LocatedObu]) -> Option<Arc<Self>> {
        let records = records
            .iter()
            .filter(|r| {
                matches!(
                    r.obu.header().obu_type,
                    Av2ObuType::Msdo
                        | Av2ObuType::LayerConfigurationRecord
                        | Av2ObuType::AtlasSegment
                        | Av2ObuType::OperatingPointSet
                        | Av2ObuType::SequenceHeader
                        | Av2ObuType::MetadataShort
                        | Av2ObuType::MetadataGroup
                )
            })
            .map(|r| snapshot(r, Origin::External))
            .collect();
        Self::new(records)
    }
}

/// Immutable, resolved parameter snapshot. An unreferenced sequence OBU is not
/// an activation. The exact source offsets remain attached across temporal units.
#[derive(Debug, Clone)]
pub struct Av2FrameConfig {
    sequence: Parameter,
    multi_frame: Option<Parameter>,
    content: Option<FrameContent>,
    headers: Option<Arc<ExternalHeaders>>,
}

impl Av2FrameConfig {
    fn headers(&self) -> &[Parameter] {
        self.headers.as_ref().map_or(&[], |h| &h.records)
    }

    /// Surviving external temporal-unit and extended-layer declarations
    /// in input order, with their original Annex B length-prefix offsets.
    /// Per-frame parameters have their own active-source accessors.
    pub fn external_parameters(&self) -> impl ExactSizeIterator<Item = (usize, &Av2Obu)> {
        self.headers().iter().map(|p| (p.offset, &p.obu))
    }

    /// Byte identity of the external declarations, independent of framing
    /// and source position. The active SH is compared by same_coding_parameters,
    /// whether supplied externally or repeated at a frame boundary.
    pub fn same_external_parameters(&self, other: &Self) -> bool {
        if let (Some(a), Some(b)) = (&self.headers, &other.headers)
            && Arc::ptr_eq(a, b)
        {
            return true;
        }
        let extra = |p: &&Parameter| !same_parameter(p, &self.sequence);
        self.headers()
            .iter()
            .filter(extra)
            .map(|p| (p.obu.header(), p.obu.payload()))
            .eq(other
                .headers()
                .iter()
                .filter(|p| !same_parameter(p, &other.sequence))
                .map(|p| (p.obu.header(), p.obu.payload())))
    }

    pub fn sequence(&self) -> &Av2Obu {
        &self.sequence.obu
    }
    pub fn sequence_offset(&self) -> usize {
        self.sequence.offset
    }
    /// Whether the active definition was installed through external means.
    pub fn sequence_is_external(&self) -> bool {
        self.sequence.origin == Origin::External
    }
    pub fn multi_frame(&self) -> Option<&Av2Obu> {
        self.multi_frame.as_ref().map(|p| &p.obu)
    }
    pub fn multi_frame_offset(&self) -> Option<usize> {
        self.multi_frame.as_ref().map(|p| p.offset)
    }
    pub fn multi_frame_is_external(&self) -> bool {
        self.multi_frame
            .as_ref()
            .is_some_and(|p| p.origin == Origin::External)
    }
    fn content_parameter(&self) -> Option<&Parameter> {
        match self.content.as_ref()? {
            FrameContent::Obu(p) => Some(p),
            FrameContent::Properties(_) => None,
        }
    }
    /// A direct or inherited physical CI, never a container property.
    pub fn content_obu(&self) -> Option<&Av2Obu> {
        Some(&self.content_parameter()?.obu)
    }
    pub fn content_offset(&self) -> Option<usize> {
        Some(self.content_parameter()?.offset)
    }
    pub fn content_is_external(&self) -> bool {
        match &self.content {
            Some(FrameContent::Obu(p)) => p.origin == Origin::External,
            Some(FrameContent::Properties(_)) => true,
            None => false,
        }
    }
    /// None means no CI was selected. The §7.3.8.11 defaults have no wire origin.
    pub fn content_interpretation(&self) -> Option<&Av2ContentInterpretation> {
        match self.content.as_ref()? {
            FrameContent::Obu(p) => p.obu.content_interpretation(),
            FrameContent::Properties(value) => Some(value),
        }
    }
    pub fn color(&self) -> Option<Av2Color> {
        self.content_interpretation()?.color()
    }

    /// After routing by §7.6, a repeated sequence header may name the
    /// same stream using a different X identifier. Retain both originals.
    pub(crate) fn same_stream_sequence(&self, other: &Self) -> bool {
        same_available_header(&self.sequence, &other.sequence)
    }

    /// Changes to the signalled interpretation also change the media
    /// configuration. Repetition in another TU or additional trailing zero
    /// bytes on the active sequence header do not.
    pub fn same_decoder_config(&self, other: &Self) -> bool {
        self.same_multi_frame(other) && self.same_base_config(other)
    }

    fn same_base_config(&self, other: &Self) -> bool {
        same_parameter(&self.sequence, &other.sequence)
            && self.same_external_parameters(other)
            && self.content_interpretation() == other.content_interpretation()
    }

    /// A frame may select a different in-band MFH while still depending on
    /// earlier frames. Keep its exact decoder snapshot for ordered replay.
    pub fn is_inband_mfh_update(&self, next: &Self) -> bool {
        !self.multi_frame_is_external()
            && !next.multi_frame_is_external()
            && !self.same_multi_frame(next)
            && self.same_base_config(next)
    }

    /// Compare only the sequence and MFH. Container bindings that map CI to
    /// separate properties must check those properties independently.
    pub fn same_coding_parameters(&self, other: &Self) -> bool {
        same_parameter(&self.sequence, &other.sequence) && self.same_multi_frame(other)
    }

    fn same_multi_frame(&self, other: &Self) -> bool {
        match (&self.multi_frame, &other.multi_frame) {
            (Some(a), Some(b)) => same_parameter(a, b),
            (None, None) => true,
            _ => false,
        }
    }

    /// Include the two Arc counters and the nested dynamic syntax allocations.
    pub fn retained_heap_bytes(&self) -> usize {
        charge(&self.sequence)
            + self.multi_frame.as_ref().map_or(0, charge)
            + self.headers.as_ref().map_or(0, |h| h.heap_bytes)
            + match &self.content {
                Some(FrameContent::Obu(p)) => charge(p),
                Some(FrameContent::Properties(_)) => {
                    2 * size_of::<usize>() + size_of::<Av2ContentInterpretation>()
                }
                None => 0,
            }
    }

    pub(super) fn display_size(
        &self,
        coded: Option<(u32, u32)>,
    ) -> Result<Option<(u32, u32)>, Problem> {
        let Some((width, height)) = coded else {
            return Ok(None);
        };
        self.visible_rect(width, height)
            .map(|(_, _, w, h)| Some((w, h)))
    }

    pub(crate) fn visible_rect(
        &self,
        width: u32,
        height: u32,
    ) -> Result<(u32, u32, u32, u32), Problem> {
        use crate::seq::Av2ChromaFormat;
        let seq = &self.syntax().prefix;
        let max_w = seq.max_frame_width();
        let max_h = seq.max_frame_height();
        if width == 0 || height == 0 || width > max_w || height > max_h {
            return Err(Problem::InvalidCrop);
        }
        let Some(crop) = &seq.cropping_window else {
            return Ok((0, 0, width, height));
        };
        let left = u32::from(crop.seq_cropping_win_left_offset) * width / max_w;
        let right = u32::from(crop.seq_cropping_win_right_offset) * width / max_w;
        let top = u32::from(crop.seq_cropping_win_top_offset) * height / max_h;
        let bottom = u32::from(crop.seq_cropping_win_bottom_offset) * height / max_h;
        if left + right >= width
            || top + bottom >= height
            || (matches!(
                seq.chroma_format_idc,
                Av2ChromaFormat::Yuv420 | Av2ChromaFormat::Yuv422
            ) && !left.is_multiple_of(2))
            || (seq.chroma_format_idc == Av2ChromaFormat::Yuv420 && !top.is_multiple_of(2))
        {
            return Err(Problem::InvalidCrop);
        }
        Ok((left, top, width - left - right, height - top - bottom))
    }

    /// The sequence selected through this frame's direct or MFH reference.
    pub fn syntax(&self) -> &Av2SequenceHeader {
        self.sequence()
            .sequence_syntax()
            .expect("validated sequence")
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct Parameters {
    pub(super) routing: crate::lcr::Av2LayerContext,
    pub(super) operating_points: crate::ops::Av2OperatingPointContext,
    headers: Option<Arc<ExternalHeaders>>,
    // Domains are independently bounded by the 5-bit extended layer and the
    // sequence/MFH UVLC limits. Never key these maps by a caller-supplied offset.
    layers: BTreeMap<u8, Layer>,
    external: BTreeMap<u8, Layer>,
}

/// §§7.4.4, 7.4.6. This state follows the logical stream through MSDO
/// permutations, including temporal units in which the stream is absent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Entry {
    #[default]
    Fresh,
    OpenStart,
    Sequential,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Layer {
    pub(super) entry: Entry,
    pub(super) references: crate::frame::Av2ReferenceState,
    pub(super) output: Option<Box<super::output::LayerOutput<metadata::OutputTimes>>>,
    pub(super) last_timecode: Option<crate::metadata::Av2ResolvedTimecode>,
    metadata: metadata::LayerMetadata,
    // Only during an OLK/RAS TU. Never retained by a committed assembly.
    cold_metadata: Option<Box<metadata::LayerMetadata>>,
    sequences: BTreeMap<u8, Parameter>,
    // §7.3.6 constrains repetitions of the selected ID. Retain the first
    // conflict until activation, including conflicts in external parameters.
    conflicts: BTreeMap<u8, usize>,
    // Only while assembling a CLK TU. The prior CVS may have activated
    // an external SH that the incoming CVS can supersede (§§7.3.6, 7.3.8.1).
    previous_external: Option<u8>,
    multi: BTreeMap<u8, Parameter>,
    // Only between an OLK and the next TU of this X layer. The 15
    // addressable MFH IDs share the existing physical definitions.
    pre_open_multi: BTreeMap<u8, Parameter>,
    content: Content,
    pub(super) matrices: MatrixState,
    grain: [Option<Parameter>; MAX_FILM_GRAIN],
    // Pre-OLK in-band models and subsequent leading updates are available
    // only during sequential decoding of leading TUs (§7.4.4).
    leading_grain: [Option<Parameter>; MAX_FILM_GRAIN],
    // A later frame in this TU may restore the same values. That cannot
    // undo an earlier supersession of the externally supplied definition.
    superseded_grain: u8,
    leading: Option<Box<Leading>>,
    active: Option<Parameter>,
    seen_layers: u8,
    // Before activation keep each new M or higher T at its first
    // occurrence. At most seven M and three T increases are possible.
    prefix_layers: Vec<(Av2ObuHeader, usize)>,
}

/// Leading-only declarations must not become dependencies of regular frames
/// (§7.4.4). CI repetitions are identical to the active interpretation, so
/// retain the original regular source. Film grain slot updates can change it.
#[derive(Debug, Clone)]
struct Leading {
    metadata: metadata::LayerMetadata,
    sequences: BTreeMap<u8, Parameter>,
    multi: BTreeMap<u8, Parameter>,
    content: Content,
}

// §§5.2.2, 7.3.6, 7.3.8.1, 7.6. Both slots already belong to the
// selected stream. A sequence header is always M0/T0, but its physical X
// can change at an MSDO reassignment. Keep wire identity stricter.
fn same_available_header(a: &Parameter, b: &Parameter) -> bool {
    let (left, right) = (a.obu.header(), b.obu.header());
    if left == right {
        return same_parameter(a, b);
    }
    left.obu_type == Av2ObuType::SequenceHeader
        && right.obu_type == left.obu_type
        && parameter_payload(&a.obu) == parameter_payload(&b.obu)
}

/// Preserve the original physical source when the two decoding paths
/// agree. A changed or newly introduced slot needs a regular declaration.
fn surviving_headers(
    mut prior: BTreeMap<u8, Parameter>,
    live: &BTreeMap<u8, Parameter>,
) -> BTreeMap<u8, Parameter> {
    prior.retain(|id, p| live.get(id).is_some_and(|q| same_available_header(p, q)));
    prior
}

/// One extended layer. Only direct declarations are stored. A higher layer
/// resolves the highest eligible lower declaration through MLayerPresenceMap.
#[derive(Debug, Clone, Default)]
struct Content {
    direct: BTreeMap<u8, Parameter>,
    // An OLK resets the available values, but does not start a new CVS in
    // sequential decoding. Keep only the original syntax for consistency checks.
    before_open: Option<BTreeMap<u8, Av2ContentInterpretation>>,
}

impl Content {
    fn begin_open(&mut self, previous: &mut Self) {
        self.before_open = Some(previous.before_open.take().unwrap_or_else(|| {
            previous
                .direct
                .iter()
                .map(|(&m, p)| (m, *p.obu.content_interpretation().expect("CI OBU")))
                .collect()
        }));
    }

    fn define(&mut self, record: &Av2LocatedObu, origin: Origin) -> Av2CodecResult<()> {
        let m = record.obu.header().mlayer_id();
        let value = record.obu.content_interpretation().expect("CI OBU");
        let original = match &self.before_open {
            Some(first) => Some(
                first
                    .get(&m)
                    .ok_or_else(|| Problem::MissingContent(m).at(record.offset))?,
            ),
            None => self
                .direct
                .get(&m)
                .and_then(|p| p.obu.content_interpretation()),
        };
        if original.is_some_and(|v| v != value) {
            return Err(Problem::ContentChange(m).at(record.offset));
        }
        // §6.4.12 constrains the clock values when present. Absence in
        // another layer does not by itself signal a conflicting clock.
        if let Some(clock) = value.timing_info
            && self.direct.values().any(|p| {
                p.obu
                    .content_interpretation()
                    .and_then(|ci| ci.timing_info)
                    .is_some_and(|v| v != clock)
            })
        {
            return Err(Problem::ContentTiming.at(record.offset));
        }
        self.direct.insert(m, snapshot(record, origin));
        Ok(())
    }

    fn resolve(&self, seq: &Av2SequenceHeader, m: u8) -> Option<&Parameter> {
        self.direct
            .range(..=m)
            .rev()
            .find(|&(&k, _)| seq.layer_present(m, k))
            .map(|(_, p)| p)
    }

    // §7.3.8.10 requires an original declaration in this layer. After
    // an OLK, §7.3.8.11 also requires equality with the current inherited
    // parameters or reset defaults, even if this layer omitted its CI there.
    fn repeat(&self, seq: &Av2SequenceHeader, record: &Av2LocatedObu) -> Av2CodecResult<()> {
        let m = record.obu.header().mlayer_id();
        if self.direct.contains_key(&m) {
            // The original is still active. define() checks its contents.
            return Ok(());
        }
        let original = self
            .before_open
            .as_ref()
            .and_then(|first| first.get(&m))
            .ok_or_else(|| Problem::MissingContent(m).at(record.offset))?;
        let active = self
            .resolve(seq, m)
            .and_then(|p| p.obu.content_interpretation())
            .copied()
            .unwrap_or_default();
        if *original != active {
            return Err(Problem::ContentChange(m).at(record.offset));
        }
        Ok(())
    }
}

impl super::Av2TemporalAssembler {
    /// Whether skipping a group of declarations would leave the same
    /// persistent metadata, including shadowed global values and the
    /// decoded timecode fields available to the next instruction.
    pub fn same_metadata_state(&self, other: &Self) -> bool {
        let left = &self.parameters.layers;
        let right = &other.parameters.layers;
        left.len() == right.len()
            && left.iter().all(|(x, a)| {
                right.get(x).is_some_and(|b| {
                    a.last_timecode == b.last_timecode
                        && a.metadata.same_state(&b.metadata)
                        && match (&a.leading, &b.leading) {
                            (Some(a), Some(b)) => a.metadata.same_state(&b.metadata),
                            (None, None) => true,
                            _ => false,
                        }
                })
            })
    }
}

impl Parameters {
    pub(super) fn offsets(&self) -> impl Iterator<Item = usize> + '_ {
        self.external
            .values()
            .chain(self.layers.values())
            .flat_map(|layer| {
                layer
                    .sequences
                    .values()
                    .chain(layer.multi.values())
                    .chain(layer.pre_open_multi.values())
                    .chain(
                        layer
                            .leading
                            .iter()
                            .flat_map(|l| l.sequences.values().chain(l.multi.values())),
                    )
                    .chain(layer.content.direct.values())
                    .chain(layer.leading.iter().flat_map(|l| l.content.direct.values()))
                    .chain(layer.grain.iter().flatten())
                    .chain(layer.leading_grain.iter().flatten())
                    .chain(layer.matrices.parameters())
                    .chain(layer.active.iter())
                    .chain(layer.metadata.parameters())
                    .chain(layer.leading.iter().flat_map(|l| l.metadata.parameters()))
                    .map(|header| header.offset)
                    .chain(layer.prefix_layers.iter().map(|&(_, offset)| offset))
            })
            .chain(self.operating_points.offsets())
            .chain(self.routing.offsets())
            .chain(self.external_metadata().map(|p| p.offset))
    }

    pub(super) fn from_external(records: &[Av2LocatedObu]) -> Av2CodecResult<Self> {
        let mut result = Self::default();
        for record in records {
            let h = record.obu.header();
            result.routing.define(record, true)?;
            if matches!(
                h.obu_type,
                Av2ObuType::Msdo | Av2ObuType::LayerConfigurationRecord | Av2ObuType::AtlasSegment
            ) {
                continue;
            }
            // §7.3.7 permits targeted global prefix metadata. Its lifetime
            // starts when the first picture of each X layer is activated.
            if result.external.is_empty() && metadata::external(&record.obu) {
                continue;
            }
            if let Some(set) = record.obu.operating_point_set() {
                result
                    .operating_points
                    .apply_external(h, set, record.offset)
                    .map_err(|e| e.at_frame(record.offset))?;
                continue;
            }
            let layer = result.external.entry(h.xlayer_id()).or_default();
            // An external bank is not a TU prefix (§7.3.8.1). Unused
            // MFH, QM and film-grain slots can target other layers.
            // Validate their dependencies when referenced. SH and direct
            // CI instead bind to the layer at sequence activation.
            if matches!(
                h.obu_type,
                Av2ObuType::SequenceHeader | Av2ObuType::ContentInterpretation
            ) {
                layer
                    .observe(h, record.offset)
                    .map_err(|e| e.at(record.offset))?;
            }
            match h.obu_type {
                Av2ObuType::SequenceHeader => layer.define_sequence(record, Origin::External)?,
                Av2ObuType::MultiFrameHeader => layer.define_multi(record, Origin::External)?,
                Av2ObuType::QuantizationMatrix => layer.matrices.store(record, Origin::External)?,
                Av2ObuType::FilmGrain => layer.define_grain(record, Origin::External),
                Av2ObuType::ContentInterpretation => {
                    layer.content.define(record, Origin::External)?;
                }
                other => return Err(Problem::UnsupportedExternalParameter(other).at(record.offset)),
            }
        }
        for layer in result.external.values_mut() {
            layer.matrices.begin_unit(false);
        }
        result.headers = ExternalHeaders::capture(records);
        result.discard_in_band();
        Ok(result)
    }

    pub(super) fn discard_in_band(&mut self) {
        self.routing.discard_in_band();
        self.operating_points.discard_in_band();
        self.layers.clone_from(&self.external);
    }

    pub(super) fn layer(&mut self, x: u8) -> &mut Layer {
        self.layers.entry(x).or_default()
    }

    // A single extended layer need not use X0 (§6.2.2). Neither its ID nor
    // an unused LCR proves there is another stream (§§7.3.1 and 7.3.8).
    pub(super) fn starts_access(&self, obus: &[Av2LocatedObu]) -> bool {
        if self
            .routing
            .declared_layers()
            .is_some_and(|layers| layers.count_ones() > 1)
            || self
                .external
                .values()
                .filter(|layer| !layer.sequences.is_empty())
                .nth(1)
                .is_some()
        {
            return true;
        }
        let mut first = None;
        obus.iter().any(|record| {
            let h = record.obu.header();
            record.obu.msdo().is_some()
                || super::unit::random_access_kind(h.obu_type)
                || (record.obu.starts_frame()
                    && *first.get_or_insert(h.xlayer_id()) != h.xlayer_id())
        })
    }

    // Evaluate after simultaneous namespace moves and CMVS resets.
    pub(super) fn started_layers(&self) -> u32 {
        self.layers.iter().fold(0, |mask, (&x, layer)| {
            if layer.entry == Entry::Fresh {
                mask
            } else {
                mask | (1 << x)
            }
        })
    }

    fn external_metadata(&self) -> impl Iterator<Item = &Parameter> {
        self.headers.iter().flat_map(|h| h.metadata())
    }

    pub(super) fn bind_metadata(
        &mut self,
        frame: &mut super::Av2CodedFrame,
        first: bool,
        global: &[Parameter],
        local: &[Parameter],
        budget: &mut metadata::Budget,
    ) -> Av2CodecResult<()> {
        let x = frame.header().xlayer_id();
        let layer = self.layers.get_mut(&x).expect("activated layer");
        let seq = layer
            .active
            .as_ref()
            .expect("active sequence")
            .obu
            .sequence_syntax()
            .expect("sequence");
        let bind = |state: &mut metadata::LayerMetadata,
                    frame: &mut super::Av2CodedFrame,
                    budget: &mut metadata::Budget| {
            if first {
                state.begin(frame.config().sequence_offset())?;
                if !state.started() {
                    let external = self.headers.iter().flat_map(|h| h.metadata()).cloned();
                    state.receive(external, seq, x, Some(frame))?;
                }
                state.receive(global.iter().cloned(), seq, x, Some(frame))?;
            }
            state.forward(frame)?;
            state.receive(local.iter().cloned(), seq, x, Some(frame))?;
            state.select(frame, budget)
        };
        // A prior cancellation can leave no selected source at all.
        // Verify that starting here would not revive a stale external
        // value, including one currently shadowed by a local update.
        bind(&mut layer.metadata, frame, budget)?;
        if let Some(state) = &mut layer.cold_metadata {
            let actual = std::mem::take(&mut frame.metadata);
            let replay = bind(state, frame, &mut metadata::Budget::default());
            let alternate = std::mem::replace(&mut frame.metadata, actual);
            if replay.is_err()
                || !frame.metadata.same_selection(&alternate)
                || !layer.metadata.same_state(state)
            {
                frame.metadata.requires_prior = true;
                layer.cold_metadata = None;
            }
        }
        Ok(())
    }

    pub(super) fn finish_metadata(
        &mut self,
        present: u32,
        global: &[Parameter],
        has_updates: bool,
    ) -> Av2CodecResult<()> {
        // External records were charged when installed. With no incoming
        // declaration, layers can only reuse or release that bounded set.
        // Do not rescan dormant layers or allocate a deduplication set.
        if !has_updates {
            for (&x, layer) in &mut self.layers {
                if present & (1 << x) != 0 {
                    layer.cold_metadata = None;
                    layer.metadata.end();
                }
            }
            return Ok(());
        }
        let mut budget = metadata::Budget::default();
        for p in self.external_metadata() {
            budget.retain(p)?;
        }
        for (&x, layer) in &mut self.layers {
            layer.cold_metadata = None;
            if present & (1 << x) == 0
                && !global.is_empty()
                && layer.metadata.started()
                && let Some(seq) = layer.active.as_ref().and_then(|p| p.obu.sequence_syntax())
            {
                layer.metadata.begin(global[0].offset)?;
                layer
                    .metadata
                    .receive(global.iter().cloned(), seq, x, None)?;
            }
            layer.metadata.end();
            for p in layer
                .metadata
                .parameters()
                .chain(layer.leading.iter().flat_map(|l| l.metadata.parameters()))
            {
                budget.retain(p)?;
            }
        }
        Ok(())
    }

    // Only a successful TU may retire external sources. Ordinary pictures
    // share their snapshot in O(1), without walking the parameter bank.
    pub(super) fn commit_headers(&mut self, unit: &mut super::Av2TemporalUnit) {
        let mut ops = false;
        let mut layers = false;
        let mut sequences = false;
        for r in unit.obus() {
            let h = r.obu.header();
            let x = h.xlayer_id();
            if unit.waiting_xlayers() & (1 << x) != 0 {
                continue;
            }
            match h.obu_type {
                Av2ObuType::ClosedLoopKey => {
                    if let (Some(bank), Some(layer)) =
                        (self.external.get_mut(&x), self.layers.get_mut(&x))
                    {
                        sequences |= bank.retire_sequence(layer);
                    }
                }
                Av2ObuType::MultiFrameHeader => {
                    let id = r
                        .obu
                        .multi_frame_header()
                        .expect("multi-frame OBU")
                        .mfh_id_minus_1
                        + 1;
                    if let Some(bank) = self.external.get_mut(&x)
                        && bank.multi.get(&id).is_some_and(|old| {
                            old.obu.header() != h || old.obu.payload() != r.obu.payload()
                        })
                    {
                        bank.multi.remove(&id);
                    }
                    // §§7.3.8.1, 7.4.4. A leading update takes ownership
                    // of the slot even if its bytes repeat an earlier MFH.
                    // Only a surviving external declaration is independent.
                    if let Some(saved) = self.layers.get_mut(&x).and_then(|l| l.leading.as_mut()) {
                        if let Some(source) = self.external.get(&x).and_then(|b| b.multi.get(&id)) {
                            saved.multi.insert(id, source.clone());
                        } else {
                            saved.multi.remove(&id);
                        }
                    }
                }
                Av2ObuType::FilmGrain => {
                    if let Some(layer) = self.layers.get_mut(&x)
                        && layer.leading.is_some()
                    {
                        // commit_models already retired any superseded
                        // external source. Apply the same rule per FGM slot.
                        let external = self.external.get(&x);
                        for (id, _) in r.obu.film_grain().expect("film grain OBU").models() {
                            let i = usize::from(id);
                            layer.grain[i] = external.and_then(|b| b.grain[i].clone());
                        }
                    }
                }
                Av2ObuType::OperatingPointSet => ops = true,
                Av2ObuType::Msdo
                | Av2ObuType::LayerConfigurationRecord
                | Av2ObuType::AtlasSegment => layers = true,
                _ => {}
            }
        }
        let Some(headers) = &self.headers else { return };
        if ops || layers || sequences {
            let external_sets = ops.then(|| {
                self.operating_points
                    .external_sources()
                    .map(|s| (s.xlayer_id, s.ops_id))
                    .collect::<std::collections::BTreeSet<_>>()
            });
            let keep = |p: &Parameter| {
                if sequences && let Some(seq) = p.obu.sequence_header() {
                    return self
                        .external
                        .get(&p.obu.header().xlayer_id())
                        .is_some_and(|bank| bank.sequences.contains_key(&seq.seq_header_id));
                }
                if let Some(sets) = &external_sets
                    && let Some(set) = p.obu.operating_point_set()
                {
                    return set.operating_points().is_empty()
                        || sets.contains(&(p.obu.header().xlayer_id(), set.ops_id));
                }
                !layers || self.routing.retains_external(&p.obu)
            };
            if !headers.records.iter().all(keep) {
                self.headers = ExternalHeaders::new(
                    headers
                        .records
                        .iter()
                        .filter(|p| keep(p))
                        .cloned()
                        .collect(),
                );
            }
        }
        for frame in &mut unit.frames {
            frame.config.headers.clone_from(&self.headers);
        }
    }

    /// External HLS remains available until superseded (§7.3.8.1). Retire a
    /// changed model only after the whole TU succeeds. An unrelated slot in
    /// the same OBU, or a repetition with a different mask, stays available.
    pub(super) fn commit_models(&mut self) {
        for (x, external) in &mut self.external {
            let Some(layer) = self.layers.get(x) else {
                continue;
            };
            external.matrices.retire_superseded(&layer.matrices);
            if layer.superseded_grain != 0 {
                for (id, old) in external.grain.iter_mut().enumerate() {
                    if layer.superseded_grain & (1 << id) != 0 {
                        *old = None;
                    }
                }
            }
        }
    }

    pub(super) fn bind_matrices(
        &mut self,
        record: &Av2LocatedObu,
        seq: &Av2SequenceHeader,
        info: &crate::frame::Av2FrameInfo,
        first: bool,
    ) -> Av2CodecResult<Bindings> {
        let x = record.obu.header().xlayer_id();
        let external = self.external.get(&x).map(|layer| &layer.matrices);
        self.layers
            .entry(x)
            .or_default()
            .matrices
            .bind(record, seq, info, first, external)
    }

    /// §7.6. Move the complete decoder state, including dormant parameter
    /// slots and pending outputs. A permutation must read all old entries
    /// before writing the first destination.
    pub(super) fn remap_streams(&mut self, renamed: &[(u8, u8)]) {
        let moved: Vec<_> = renamed
            .iter()
            .map(|&(old, new)| (new, self.layers.remove(&old)))
            .collect();
        for (new, layer) in moved {
            if let Some(layer) = layer {
                self.layers.insert(new, layer);
            } else {
                self.layers.remove(&new);
            }
        }
    }

    /// Check all streams before resetting even one of their clocks.
    pub(super) fn validate_pending_outputs(&self) -> Av2CodecResult<()> {
        self.layers
            .values()
            .try_for_each(super::output::validate_pending)
    }

    /// A CMVS boundary invalidates references even for absent extended layers.
    pub(super) fn end_multistream(&mut self) -> Av2CodecResult<()> {
        self.validate_pending_outputs()?;
        self.operating_points.begin_sequence(GLOBAL_XLAYER_ID);
        for layer in self.layers.values_mut() {
            layer.entry = Entry::Fresh;
            layer.references = Default::default();
            layer.output = None;
            layer.last_timecode = None;
            layer.metadata = Default::default();
            if let Some(leading) = &mut layer.leading {
                leading.metadata = Default::default();
            }
        }
        Ok(())
    }

    /// §7.3.8.1 requires independently available HLS at every random access
    /// point. Only a CLK unlocks the active sequence in its extended layer.
    pub(super) fn random_access(&mut self, x: u8, kind: Av2ObuType) -> Av2CodecResult<()> {
        if kind == Av2ObuType::ClosedLoopKey {
            if let Some(layer) = self.layers.get(&x) {
                super::output::validate_pending(layer)?;
            }
            self.operating_points.begin_sequence(x);
        }
        self.operating_points.random_access(x);
        let mut available = self.external.get(&x).cloned().unwrap_or_default();
        if kind == Av2ObuType::ClosedLoopKey
            && let Some((id, active)) = self.layers.get(&x).and_then(Layer::active_sequence)
            && let Some(old) = available.sequences.get(&id)
            && same_available_header(old, active)
        {
            available.previous_external = Some(id);
        }
        let has_external_metadata = self
            .external_metadata()
            .any(|p| p.obu.metadata().is_some_and(|v| !v.cancellations_only()));
        // §7.3.8.1. A waiting stream has not activated its old X's
        // declarations. Its first OLK/RAS starts with the bank for the
        // current X, just as it would if no earlier units were supplied.
        if kind != Av2ObuType::ClosedLoopKey
            && let Some(layer) = self.layers.get_mut(&x)
            && let Some(active) = layer.active.take()
        {
            available.entry = layer.entry;
            available.references = std::mem::take(&mut layer.references);
            available.output = layer.output.take();
            available.last_timecode = layer.last_timecode.take();
            available.metadata = std::mem::take(&mut layer.metadata);
            if available.metadata.started()
                && (has_external_metadata || available.metadata.has_active())
            {
                available.cold_metadata = Some(Box::default());
            }
            // A RAS may follow hidden frames and only resets dependent layers.
            // Apply reset_qm() at the actual frame header, after this TU's updates.
            available.matrices = std::mem::take(&mut layer.matrices);
            available.seen_layers |= layer.seen_layers;
            available.prefix_layers = std::mem::take(&mut layer.prefix_layers);
            // §7.3.8.11 resets CI on CLK and OLK, not a switch frame.
            if kind == Av2ObuType::RasFrame {
                // A matching in-band repetition cannot make a declaration
                // installed externally unavailable to a cold start.
                layer.content.direct.append(&mut available.content.direct);
                available.content = std::mem::take(&mut layer.content);
            } else {
                available.content.begin_open(&mut layer.content);
                // A cold start skips leading TUs. Keep the previous physical
                // source for them without hiding persistent external models.
                for (id, old) in layer.grain.iter_mut().enumerate() {
                    if available.grain[id].is_none() {
                        available.leading_grain[id] = old.take();
                    }
                }
            }
            // An earlier in-band update can have superseded an external
            // header. Never resurrect a stale external version at OLK/RAS.
            available.sequences = surviving_headers(available.sequences, &layer.sequences);
            available.multi = surviving_headers(available.multi, &layer.multi);
            // §§7.3.8.7, 7.4.4. A sequential leading picture may still
            // select an older MFH. The OLK itself cannot depend on it.
            if kind == Av2ObuType::OpenLoopKey {
                let seq = active.obu.sequence_header().expect("active sequence");
                layer.multi.retain(|id, m| {
                    !available.multi.contains_key(id)
                        && m.obu
                            .multi_frame_header()
                            .is_some_and(|h| h.mfh_seq_header_id == seq.seq_header_id)
                });
                available.pre_open_multi = std::mem::take(&mut layer.multi);
            }
            available.active = Some(active);
        }
        self.layers.insert(x, available);
        Ok(())
    }
}

pub(crate) fn snapshot(record: &Av2LocatedObu, origin: Origin) -> Parameter {
    Arc::new(Definition {
        offset: record.offset,
        obu: record.obu.detached(),
        origin,
    })
}

impl Layer {
    pub(super) fn begin_temporal_unit(&mut self, leading: bool) {
        self.superseded_grain = 0;
        self.matrices.begin_unit(leading);
        if leading {
            self.leading.get_or_insert_with(|| {
                Box::new(Leading {
                    metadata: self.metadata.clone(),
                    sequences: self.sequences.clone(),
                    multi: self.multi.clone(),
                    content: self.content.clone(),
                })
            });
            // Snapshot the regular view first. Any definitions repeated
            // in the OLK TU already superseded these deferred entries.
            self.multi.append(&mut self.pre_open_multi);
        } else if let Some(previous) = self.leading.take() {
            self.metadata = previous.metadata;
            self.sequences = surviving_headers(previous.sequences, &self.sequences);
            self.multi = surviving_headers(previous.multi, &self.multi);
        }
        if !leading {
            self.pre_open_multi.clear();
            self.leading_grain.fill(None);
        }
    }

    fn define_grain(&mut self, record: &Av2LocatedObu, origin: Origin) {
        let updates = record.obu.film_grain().expect("film grain OBU");
        let source = snapshot(record, origin);
        for (id, model) in updates.models() {
            let slot = &mut self.grain[usize::from(id)];
            if origin == Origin::InBand
                && let Some(old) = slot
            {
                let previous = old.obu.film_grain().expect("film grain OBU");
                if !crate::frame::same_layer(old.obu.header(), source.obu.header())
                    || previous.fgm_chroma_idc != updates.fgm_chroma_idc
                    || previous.model(id) != Some(model)
                {
                    self.superseded_grain |= 1 << id;
                    *slot = None;
                }
            }
            // Keep the regular binding for comparison until the TU commits.
            // A changed model invalidates it even if later restored.
            let leading = &mut self.leading_grain[usize::from(id)];
            if self.leading.is_some() {
                *leading = Some(source.clone());
            } else {
                *leading = None;
                *slot = Some(source.clone());
            }
        }
    }

    pub(super) fn store_grain(
        &mut self,
        record: &Av2LocatedObu,
        frame_updates: &mut u8,
    ) -> Av2CodecResult<()> {
        let mask = record
            .obu
            .film_grain()
            .expect("film grain OBU")
            .fgm_update_flags();
        let duplicate = *frame_updates & mask;
        if duplicate != 0 {
            return Err(
                Problem::DuplicateFilmGrain(duplicate.trailing_zeros() as u8).at(record.offset),
            );
        }
        *frame_updates |= mask;
        self.define_grain(record, Origin::InBand);
        Ok(())
    }

    pub(super) fn bind_grain(
        &self,
        record: &Av2LocatedObu,
        seq: &Av2SequenceHeader,
        id: u8,
    ) -> Av2CodecResult<FilmGrainBinding> {
        let i = usize::from(id);
        let p = self
            .leading
            .as_ref()
            .and_then(|_| self.leading_grain[i].as_ref())
            .or(self.grain[i].as_ref())
            .ok_or_else(|| Problem::MissingFilmGrain(id).at(record.offset))?;
        if !seq.allows_reference(record.obu.header(), p.obu.header()) {
            return Err(Problem::FilmGrainLayer(id).at(record.offset));
        }
        let model = p.obu.film_grain().expect("film grain OBU");
        if model.fgm_chroma_idc != seq.prefix.chroma_format_idc {
            return Err(Problem::FilmGrainChroma(id).at(record.offset));
        }
        Ok(FilmGrainBinding(p.clone()))
    }

    fn active_sequence(&self) -> Option<(u8, &Parameter)> {
        let active = self.active.as_ref()?;
        let seq = active.obu.sequence_header().expect("active sequence");
        Some((seq.seq_header_id, active))
    }

    fn retire_sequence(&mut self, layer: &mut Self) -> bool {
        if let Some(previous) = layer.previous_external.take()
            && let Some((id, active)) = layer.active_sequence()
            && previous == id
            && let Some(old) = self.sequences.get(&id)
            && !same_available_header(old, active)
        {
            self.sequences.remove(&id);
            self.invalidate_multi_for(id);
            return true;
        }
        false
    }

    // An MFH validated against a previous definition cannot follow a
    // reused sequence ID, either immediately or on a later cold start.
    fn invalidate_multi_for(&mut self, id: u8) {
        self.multi.retain(|_, m| {
            m.obu
                .multi_frame_header()
                .is_some_and(|h| h.mfh_seq_header_id != id)
        });
    }

    pub(super) fn store_sequence(&mut self, record: &Av2LocatedObu) -> Av2CodecResult<()> {
        self.define_sequence(record, Origin::InBand)
    }

    fn define_sequence(&mut self, record: &Av2LocatedObu, origin: Origin) -> Av2CodecResult<()> {
        let header = record.obu.sequence_header().expect("sequence OBU");
        let id = header.seq_header_id;
        let payload = parameter_payload(&record.obu);
        if let Some((current, active)) = self.active_sequence()
            && current == id
            && parameter_payload(&active.obu) != payload
        {
            return Err(Problem::SequenceChange.at(record.offset));
        }
        if let Some(old) = self.sequences.get(&id)
            && parameter_payload(&old.obu) != payload
        {
            // Only the first inline definition can replace the previous
            // CVS. Conflicting copies in this TU still prevent activation.
            if self.previous_external != Some(id) || old.origin != Origin::External {
                self.conflicts.entry(id).or_insert(record.offset);
            }
            self.invalidate_multi_for(id);
        }
        self.sequences.insert(id, snapshot(record, origin));
        Ok(())
    }

    pub(super) fn store_multi(&mut self, record: &Av2LocatedObu) -> Av2CodecResult<()> {
        self.define_multi(record, Origin::InBand)
    }

    fn define_multi(&mut self, record: &Av2LocatedObu, origin: Origin) -> Av2CodecResult<()> {
        let mfh = record.obu.multi_frame_header().expect("multi-frame OBU");
        let id = mfh.mfh_seq_header_id;
        let seq = self
            .sequences
            .get(&id)
            .ok_or_else(|| Problem::MissingSequence(id).at(record.offset))?
            .obu
            .sequence_header()
            .expect("sequence OBU");
        if let Some(size) = &mfh.frame_size
            && (size.mfh_frame_width_minus_1 > seq.max_frame_width_minus_1
                || size.mfh_frame_height_minus_1 > seq.max_frame_height_minus_1)
        {
            return Err(Problem::MultiFrameSize.at(record.offset));
        }
        let slot = mfh.mfh_id_minus_1 + 1;
        self.pre_open_multi.remove(&slot);
        self.multi.insert(slot, snapshot(record, origin));
        Ok(())
    }

    pub(super) fn activate(
        &mut self,
        record: &Av2LocatedObu,
        content: Option<&Av2LocatedObu>,
        key_layers: u8,
        discard_leading: bool,
    ) -> Av2CodecResult<Av2FrameConfig> {
        let frame = record.obu.frame_header().expect("frame OBU");
        let (id, multi_frame) = if let Some(id) = frame.seq_header_id_in_frame_header {
            (id, None)
        } else {
            let id = frame.cur_mfh_id.expect("first group");
            if let Some(multi) = self.multi.get(&id) {
                let mfh = multi.obu.multi_frame_header().expect("multi-frame OBU");
                (mfh.mfh_seq_header_id, Some(multi.clone()))
            } else if discard_leading && let Some(active) = &self.active {
                // §7.4.4. A missing pre-OLK MFH is not an input to open
                // random access. Keep the active CVS sequence and the
                // physical cur_mfh_id, without inventing an MFH binding.
                (
                    active
                        .obu
                        .sequence_header()
                        .expect("active sequence")
                        .seq_header_id,
                    None,
                )
            } else {
                return Err(Problem::MissingMultiFrame(id).at(record.offset));
            }
        };
        if let Some(&offset) = self.conflicts.get(&id) {
            return Err(Problem::SequenceChange.at(offset));
        }
        let sequence = self
            .sequences
            .get(&id)
            .ok_or_else(|| Problem::MissingSequence(id).at(record.offset))?;
        if self
            .active_sequence()
            .is_some_and(|(current, _)| current != id)
        {
            return Err(Problem::SequenceChange.at(record.offset));
        }
        let seq = sequence.obu.sequence_syntax().expect("sequence OBU");
        let header = record.obu.header();
        // §§6.2.2, 6.4.1. Both external and in-band OBUs can precede
        // the selected header. Its own M0 always consumes one layer.
        let mut seen = 1;
        for (h, offset) in std::mem::take(&mut self.prefix_layers) {
            seen |= 1 << h.mlayer_id();
            if !Self::layers_allowed(&seq.prefix, h, seen) {
                return Err(Problem::LayerDependency.at(offset));
            }
        }
        if !Self::layers_allowed(&seq.prefix, header, self.seen_layers)
            || multi_frame
                .as_ref()
                .is_some_and(|m| !seq.allows_reference(header, m.obu.header()))
        {
            return Err(Problem::LayerDependency.at(record.offset));
        }
        let m = header.mlayer_id();
        let active_content = self
            .leading
            .as_mut()
            .map_or(&mut self.content, |l| &mut l.content);
        if let Some(ci) = content {
            let at_key = (0..=m).any(|k| key_layers & (1 << k) != 0 && seq.layer_present(m, k));
            if !at_key {
                active_content.repeat(seq, ci)?;
            }
            active_content.define(ci, Origin::InBand)?;
        }
        self.active = Some(sequence.clone());
        Ok(Av2FrameConfig {
            sequence: sequence.clone(),
            multi_frame,
            headers: None,
            content: active_content
                .resolve(seq, m)
                .cloned()
                .map(FrameContent::Obu),
        })
    }

    fn layers_allowed(seq: &Av2SequenceHeaderPrefix, header: Av2ObuHeader, seen: u8) -> bool {
        seq.contains_layer(header)
            && seen.count_ones() <= u32::from(seq.seq_max_mlayer_cnt_minus_1) + 1
    }

    /// §6.4.1 counts every OBU, including trailing padding. Before activation
    /// the first frame will check this set against the sequence it selects.
    pub(super) fn observe(&mut self, header: Av2ObuHeader, offset: usize) -> Result<(), Problem> {
        let seen = self.seen_layers | (1 << header.mlayer_id());
        if let Some(active) = &self.active {
            let seq = active.obu.sequence_header().expect("active sequence");
            if !Self::layers_allowed(seq, header, seen) {
                return Err(Problem::LayerDependency);
            }
        } else if (header.mlayer_id() != 0 && seen != self.seen_layers)
            || (header.tlayer_id() != 0
                && self
                    .prefix_layers
                    .iter()
                    .all(|(h, _)| h.tlayer_id() < header.tlayer_id()))
        {
            self.prefix_layers.push((header, offset));
        }
        self.seen_layers = seen;
        Ok(())
    }
}
