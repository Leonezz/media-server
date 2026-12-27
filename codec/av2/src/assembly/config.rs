//! Sequence, multi-frame and content lifetimes (§§6.14, 6.17.2, 7.3.6, 7.3.8).

use std::{collections::BTreeMap, sync::Arc};

use super::{Av2AssemblyError as Problem, Av2LocatedObu};
use crate::{
    content::{Av2Color, Av2ContentInterpretation},
    errors::Av2CodecResult,
    obu::{Av2Obu, Av2ObuHeader, Av2ObuType, GLOBAL_XLAYER_ID},
    seq::Av2SequenceHeader,
};

/// A sample may have the same numeric offsets and bytes as its configuration
/// record. Keep provenance on the selected definition across layer snapshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    External,
    InBand,
}

#[derive(Debug)]
struct Definition {
    offset: usize,
    obu: Av2Obu,
    origin: Origin,
}

type Parameter = Arc<Definition>;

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

fn same_parameter(a: &Parameter, b: &Parameter) -> bool {
    Arc::ptr_eq(a, b) || (a.obu.header() == b.obu.header() && a.obu.payload() == b.obu.payload())
}

/// Immutable, resolved parameter snapshot. An unreferenced sequence OBU is not
/// an activation. The exact source offsets remain attached across temporal units.
#[derive(Debug, Clone)]
pub struct Av2FrameConfig {
    sequence: Parameter,
    multi_frame: Option<Parameter>,
    content: Option<FrameContent>,
}

impl Av2FrameConfig {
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

    pub(crate) fn same_sequence(&self, other: &Self) -> bool {
        same_parameter(&self.sequence, &other.sequence)
    }

    /// Changes to the signalled interpretation also change the media
    /// configuration. Repetition in another TU or extra zero padding does not.
    pub fn same_decoder_config(&self, other: &Self) -> bool {
        self.same_coding_parameters(other)
            && self.content_interpretation() == other.content_interpretation()
    }

    /// Compare only the sequence and MFH. Container bindings that map CI to
    /// separate properties must check those properties independently.
    pub fn same_coding_parameters(&self, other: &Self) -> bool {
        self.same_sequence(other)
            && match (&self.multi_frame, &other.multi_frame) {
                (Some(a), Some(b)) => same_parameter(a, b),
                (None, None) => true,
                _ => false,
            }
    }

    /// Include the two Arc counters and the nested dynamic syntax allocations.
    pub fn retained_heap_bytes(&self) -> usize {
        fn charge(p: &Parameter) -> usize {
            2 * size_of::<usize>() + size_of::<Definition>() + p.obu.retained_heap_bytes()
        }
        charge(&self.sequence)
            + self.multi_frame.as_ref().map_or(0, charge)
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
    // Domains are independently bounded by the 5-bit extended layer and the
    // sequence/MFH UVLC limits. Never key these maps by a caller-supplied offset.
    layers: BTreeMap<u8, Layer>,
    external: BTreeMap<u8, Layer>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Layer {
    pub(super) references: crate::frame::Av2ReferenceState,
    sequences: BTreeMap<u8, Parameter>,
    // §7.3.6 constrains repetitions of the selected ID. Retain the first
    // conflict until activation, including conflicts in external parameters.
    conflicts: BTreeMap<u8, usize>,
    multi: BTreeMap<u8, Parameter>,
    content: Content,
    active: Option<Parameter>,
    seen_layers: u8,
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
                    .chain(layer.content.direct.values())
                    .chain(layer.active.iter())
                    .map(|header| header.offset)
            })
    }

    pub(super) fn from_external(records: &[Av2LocatedObu]) -> Av2CodecResult<Self> {
        let mut result = Self::default();
        for record in records {
            let h = record.obu.header();
            // §7.3.7 allows global prefix metadata before the first extended
            // layer. A cancellation has no body or decoder dependency. Its
            // physical length has already contributed to later offsets.
            if result.external.is_empty()
                && h.xlayer_id() == GLOBAL_XLAYER_ID
                && record
                    .obu
                    .metadata()
                    .is_some_and(|m| !m.metadata_is_suffix && m.cancellations_only())
            {
                continue;
            }
            let layer = result.external.entry(h.xlayer_id()).or_default();
            layer.observe(h);
            match h.obu_type {
                Av2ObuType::SequenceHeader => layer.define_sequence(record, Origin::External)?,
                Av2ObuType::MultiFrameHeader => layer.define_multi(record, Origin::External)?,
                Av2ObuType::ContentInterpretation => {
                    layer.content.define(record, Origin::External)?;
                }
                other => return Err(Problem::UnsupportedExternalParameter(other).at(record.offset)),
            }
        }
        result.discard_in_band();
        Ok(result)
    }

    pub(super) fn discard_in_band(&mut self) {
        self.layers.clone_from(&self.external);
    }

    pub(super) fn layer(&mut self, x: u8) -> &mut Layer {
        self.layers.entry(x).or_default()
    }

    /// §7.3.8.1 requires independently available HLS at every random access
    /// point. Only a CLK unlocks the active sequence in its extended layer.
    pub(super) fn random_access(&mut self, x: u8, kind: Av2ObuType) {
        let mut available = self.external.get(&x).cloned().unwrap_or_default();
        if kind != Av2ObuType::ClosedLoopKey
            && let Some(layer) = self.layers.get_mut(&x)
        {
            available.references = std::mem::take(&mut layer.references);
            available.active = layer.active.take();
            available.seen_layers |= layer.seen_layers;
            // §7.3.8.11 resets CI on CLK and OLK, not a switch frame.
            if kind == Av2ObuType::RasFrame {
                // A matching in-band repetition cannot make a declaration
                // installed externally unavailable to a cold start.
                layer.content.direct.append(&mut available.content.direct);
                available.content = std::mem::take(&mut layer.content);
            } else if available.active.is_some() {
                available.content.begin_open(&mut layer.content);
            }
            // An earlier in-band update can have superseded an external
            // header. Never resurrect a stale external version at OLK/RAS.
            available.sequences.retain(|id, p| {
                layer
                    .sequences
                    .get(id)
                    .is_some_and(|live| same_parameter(p, live))
            });
            available.multi.retain(|id, p| {
                layer
                    .multi
                    .get(id)
                    .is_some_and(|live| same_parameter(p, live))
            });
        }
        self.layers.insert(x, available);
    }
}

fn snapshot(record: &Av2LocatedObu, origin: Origin) -> Parameter {
    Arc::new(Definition {
        offset: record.offset,
        obu: record.obu.detached(),
        origin,
    })
}

impl Layer {
    pub(super) fn store_sequence(&mut self, record: &Av2LocatedObu) -> Av2CodecResult<()> {
        self.define_sequence(record, Origin::InBand)
    }

    fn define_sequence(&mut self, record: &Av2LocatedObu, origin: Origin) -> Av2CodecResult<()> {
        let header = record.obu.sequence_header().expect("sequence OBU");
        let id = header.seq_header_id;
        if self.active.as_ref().is_some_and(|a| {
            a.obu
                .sequence_header()
                .is_some_and(|s| s.seq_header_id == id)
                && a.obu.payload() != record.obu.payload()
        }) {
            return Err(Problem::SequenceChange.at(record.offset));
        }
        if let Some(old) = self.sequences.get(&id)
            && old.obu.payload() != record.obu.payload()
        {
            self.conflicts.entry(id).or_insert(record.offset);
            // An MFH validated against the prior definition must not silently
            // follow a reused sequence ID.
            self.multi.retain(|_, m| {
                m.obu
                    .multi_frame_header()
                    .is_some_and(|h| h.mfh_seq_header_id != id)
            });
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
        self.multi
            .insert(mfh.mfh_id_minus_1 + 1, snapshot(record, origin));
        Ok(())
    }

    pub(super) fn activate(
        &mut self,
        record: &Av2LocatedObu,
        content: Option<&Av2LocatedObu>,
        key_layers: u8,
    ) -> Av2CodecResult<Av2FrameConfig> {
        let frame = record.obu.frame_header().expect("frame OBU");
        let (id, multi_frame) = if let Some(id) = frame.seq_header_id_in_frame_header {
            (id, None)
        } else {
            let id = frame.cur_mfh_id.expect("first group");
            let multi = self
                .multi
                .get(&id)
                .ok_or_else(|| Problem::MissingMultiFrame(id).at(record.offset))?;
            (
                multi
                    .obu
                    .multi_frame_header()
                    .expect("multi-frame OBU")
                    .mfh_seq_header_id,
                Some(multi.clone()),
            )
        };
        if let Some(&offset) = self.conflicts.get(&id) {
            return Err(Problem::SequenceChange.at(offset));
        }
        let sequence = self
            .sequences
            .get(&id)
            .ok_or_else(|| Problem::MissingSequence(id).at(record.offset))?;
        if let Some(active) = &self.active
            && active
                .obu
                .sequence_header()
                .is_some_and(|h| h.seq_header_id != id)
        {
            return Err(Problem::SequenceChange.at(record.offset));
        }
        let seq = sequence.obu.sequence_syntax().expect("sequence OBU");
        let header = record.obu.header();
        if seq.prefix.seq_lcr_id != 0 {
            return Err(Problem::UnresolvedLayerConfig(seq.prefix.seq_lcr_id).at(record.offset));
        }
        // External CI need not follow the sequence in the supplied bank.
        // Check against the actual activated header, preserving its CI offset.
        if self.active.is_none()
            && let Some(ci) = self.content.direct.values().find(|ci| {
                let h = ci.obu.header();
                h.mlayer_id() > seq.prefix.max_mlayer_id || h.tlayer_id() > seq.prefix.max_tlayer_id
            })
        {
            return Err(Problem::LayerDependency.at(ci.offset));
        }
        if header.mlayer_id() > seq.prefix.max_mlayer_id
            || header.tlayer_id() > seq.prefix.max_tlayer_id
            || self.seen_layers.count_ones() > u32::from(seq.prefix.seq_max_mlayer_cnt_minus_1) + 1
            || multi_frame
                .as_ref()
                .is_some_and(|m| !seq.allows_reference(header, m.obu.header()))
        {
            return Err(Problem::LayerDependency.at(record.offset));
        }
        let m = header.mlayer_id();
        if let Some(ci) = content {
            let at_key = (0..=m).any(|k| key_layers & (1 << k) != 0 && seq.layer_present(m, k));
            if !at_key {
                self.content.repeat(seq, ci)?;
            }
            self.content.define(ci, Origin::InBand)?;
        }
        self.active = Some(sequence.clone());
        Ok(Av2FrameConfig {
            sequence: sequence.clone(),
            multi_frame,
            content: self.content.resolve(seq, m).cloned().map(FrameContent::Obu),
        })
    }

    pub(super) fn observe(&mut self, header: Av2ObuHeader) {
        self.seen_layers |= 1 << header.mlayer_id();
    }
}
