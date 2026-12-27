//! Sequence and multi-frame header lifetimes (§§6.17.2, 7.3.6, 7.3.8).

use std::{collections::BTreeMap, sync::Arc};

use super::{Av2AssemblyError as Problem, Av2LocatedObu};
use crate::{
    errors::Av2CodecResult,
    obu::{Av2Obu, Av2ObuHeader, GLOBAL_XLAYER_ID},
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

fn same_parameter(a: &Parameter, b: &Parameter) -> bool {
    Arc::ptr_eq(a, b) || (a.obu.header() == b.obu.header() && a.obu.payload() == b.obu.payload())
}

/// Immutable, resolved parameter snapshot. An unreferenced sequence OBU is not
/// an activation. The exact source offsets remain attached across temporal units.
#[derive(Debug, Clone)]
pub struct Av2FrameConfig {
    sequence: Parameter,
    multi_frame: Option<Parameter>,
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

    pub(super) fn same_sequence(&self, other: &Self) -> bool {
        same_parameter(&self.sequence, &other.sequence)
    }

    /// Compare OBU headers and payloads. The Annex B length is framing and
    /// can have multiple equivalent LEB128 encodings (§4.11.6).
    pub fn same_decoder_config(&self, other: &Self) -> bool {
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
        charge(&self.sequence) + self.multi_frame.as_ref().map_or(0, charge)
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
    active: Option<Parameter>,
    seen_layers: u8,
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
                    .chain(layer.active.iter())
                    .map(|header| header.offset)
            })
    }

    pub(super) fn from_external(records: &[Av2LocatedObu]) -> Av2CodecResult<Self> {
        use crate::obu::Av2ObuType;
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
    pub(super) fn random_access(&mut self, x: u8, closed: bool) {
        let mut available = self.external.get(&x).cloned().unwrap_or_default();
        if !closed && let Some(layer) = self.layers.get_mut(&x) {
            available.references = std::mem::take(&mut layer.references);
            available.active = layer.active.take();
            available.seen_layers |= layer.seen_layers;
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

    pub(super) fn activate(&mut self, record: &Av2LocatedObu) -> Av2CodecResult<Av2FrameConfig> {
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
        let config = Av2FrameConfig {
            sequence: sequence.clone(),
            multi_frame,
        };
        let seq = config.syntax();
        let header = record.obu.header();
        if seq.prefix.seq_lcr_id != 0 {
            return Err(Problem::UnresolvedLayerConfig(seq.prefix.seq_lcr_id).at(record.offset));
        }
        if header.mlayer_id() > seq.prefix.max_mlayer_id
            || header.tlayer_id() > seq.prefix.max_tlayer_id
            || self.seen_layers.count_ones() > u32::from(seq.prefix.seq_max_mlayer_cnt_minus_1) + 1
            || config
                .multi_frame()
                .is_some_and(|m| !seq.allows_reference(header, m.header()))
        {
            return Err(Problem::LayerDependency.at(record.offset));
        }
        self.active = Some(sequence.clone());
        Ok(config)
    }

    pub(super) fn observe(&mut self, header: Av2ObuHeader) {
        self.seen_layers |= 1 << header.mlayer_id();
    }
}
