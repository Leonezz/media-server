//! Per-extended-layer QmSeen, QmProtected and active matrix levels.
//! Physical definitions are shared with the frame parameter cache. A level
//! can be known to use the built-in table without owning any OBU.

use std::sync::Arc;

use super::{ALL_LEVELS, NUM_CUSTOM_QMS};
use crate::{
    assembly::{
        Av2AssemblyError as Problem, Av2LocatedObu,
        config::{Origin, Parameter, charge, snapshot},
    },
    errors::Av2CodecResult,
    frame::{Av2FrameInfo, same_layer},
    obu::{Av2ObuHeader, Av2ObuType as Kind},
    seq::{Av2ChromaFormat, Av2SequenceHeader},
};

/// Sparse list of the physical sources referenced by a single frame, by level.
#[derive(Debug, Clone)]
pub(crate) struct Bindings {
    sources: Box<[(u8, Parameter)]>,
    pub(crate) requires_prior: bool,
}

impl Bindings {
    pub(crate) fn unresolved() -> Self {
        Self {
            sources: Box::default(),
            requires_prior: true,
        }
    }

    pub(crate) fn levels(&self) -> impl Iterator<Item = u8> + '_ {
        self.sources.iter().map(|(level, _)| *level)
    }

    pub(crate) fn get(&self, level: u8) -> Option<&Parameter> {
        self.sources
            .iter()
            .find(|(id, _)| *id == level)
            .map(|(_, p)| p)
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        let mut bytes = size_of_val(&*self.sources);
        for (i, (_, p)) in self.sources.iter().enumerate() {
            if !self.sources[..i].iter().any(|(_, old)| Arc::ptr_eq(old, p)) {
                bytes += charge(p);
            }
        }
        bytes
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct MatrixState {
    sources: [Option<Parameter>; NUM_CUSTOM_QMS],
    available: u16,
    protected: u16,
    // Latch supersession until the TU commits. A later update in the same
    // TU can restore the bytes, but cannot restore their external origin.
    superseded: u16,
    // A zero mask is an actual first update, distinct from no update.
    seen: Option<u16>,
    leading_updates: Option<u16>,
}

impl MatrixState {
    pub(crate) fn parameters(&self) -> impl Iterator<Item = &Parameter> {
        self.sources.iter().flatten()
    }

    pub(crate) fn begin_unit(&mut self, leading: bool) {
        self.protected = 0;
        self.seen = None;
        self.superseded = 0;
        if leading {
            self.leading_updates.get_or_insert(0);
        } else if let Some(changed) = self.leading_updates.take() {
            // §7.4.4 forbids a regular picture from depending on HLS supplied
            // by leading units. A new definition or a reset makes it usable again.
            self.available &= !changed;
            self.superseded |= changed;
            for (i, source) in self.sources.iter_mut().enumerate() {
                if changed & (1 << i) != 0 {
                    *source = None;
                }
            }
        }
    }

    pub(crate) fn store(&mut self, record: &Av2LocatedObu, origin: Origin) -> Av2CodecResult<()> {
        let bitmap = record.obu.quantization_matrix().expect("QM OBU").qm_bit_map;
        if bitmap == 0 && self.seen.is_some() {
            return Err(Problem::QuantizationMatrixResetOrder.at(record.offset));
        }
        let seen = self.seen.unwrap_or_default();
        let duplicate = seen & bitmap;
        if duplicate != 0 {
            return Err(
                Problem::DuplicateQuantizationMatrix(duplicate.trailing_zeros() as u8)
                    .at(record.offset),
            );
        }
        // §5.13: a reset marks every slot protected but no slot seen. Further
        // explicit updates in the same prefix are permitted.
        self.seen = Some(seen | bitmap);
        let updated = if bitmap == 0 { ALL_LEVELS } else { bitmap };
        let definition = snapshot(record, origin);
        for (i, source) in self.sources.iter_mut().enumerate() {
            if updated & (1 << i) != 0 {
                if origin == Origin::InBand
                    && let Some(previous) = source
                    && !same_definition(previous, &definition, i as u8)
                {
                    self.superseded |= 1 << i;
                }
                *source = Some(definition.clone());
            }
        }
        self.available |= updated;
        self.protected |= updated;
        if let Some(changed) = &mut self.leading_updates {
            *changed |= updated;
        }
        Ok(())
    }

    // External HLS remains available until a different definition supersedes
    // that level (§7.3.8.1). Only a successfully assembled TU retires it.
    pub(crate) fn retire_superseded(&mut self, active: &Self) {
        let mut removed = active.superseded & self.available;
        self.available &= !removed;
        while removed != 0 {
            self.sources[removed.trailing_zeros() as usize] = None;
            removed &= removed - 1;
        }
    }

    fn reset(&mut self, header: Av2ObuHeader, seq: &Av2SequenceHeader, external: Option<&Self>) {
        let switch = matches!(header.obu_type, Kind::Switch | Kind::RasFrame);
        for (i, source) in self.sources.iter_mut().enumerate() {
            let bit = 1 << i;
            if self.protected & bit != 0 {
                continue;
            }
            // §5.18.2 reset_qm() uses the presence map in this direction:
            // the cached definition's layer depends on the switching layer.
            if switch
                && let Some(old) = source
                && !old.obu.quantization_matrix().expect("QM OBU").is_reset()
                && !seq.layer_present(old.obu.header().mlayer_id(), header.mlayer_id())
            {
                continue;
            }
            *source = external
                .filter(|_| self.superseded & bit == 0)
                .and_then(|e| e.sources[i].clone());
            self.available |= bit;
        }
    }

    pub(crate) fn bind(
        &mut self,
        record: &Av2LocatedObu,
        seq: &Av2SequenceHeader,
        info: &Av2FrameInfo,
        first: bool,
        external: Option<&Self>,
    ) -> Av2CodecResult<Bindings> {
        self.seen = None;
        let header = record.obu.header();
        let reset = match header.obu_type {
            Kind::ClosedLoopKey | Kind::OpenLoopKey => first,
            Kind::RasFrame => true,
            Kind::Switch => info.restricted_prediction_switch == Some(true),
            _ => false,
        };
        if reset {
            self.reset(header, seq, external);
        }
        let mut selected = 0u16;
        if let Some(tools) = &info.tools {
            // §6.17.6.2 checks all signalled sets, even those not selected by
            // an individual segment. Inferred U and V repeat Y or U.
            for set in &tools.segments.matrices {
                for level in [Some(set.qm_y), set.qm_u, set.qm_v].into_iter().flatten() {
                    selected |= (1u16 << level) & ALL_LEVELS;
                }
            }
        }
        let mut sources = Vec::new();
        let mut requires_prior = false;
        while selected != 0 {
            let level = selected.trailing_zeros() as u8;
            let bit = 1 << level;
            selected &= !bit;
            if self.available & bit == 0 {
                return Err(Problem::MissingQuantizationMatrix(level).at(record.offset));
            }
            let Some(source) = &self.sources[usize::from(level)] else {
                continue;
            };
            let update = source.obu.quantization_matrix().expect("QM OBU");
            if update.qm_chroma_info_present_flag
                != (seq.prefix.chroma_format_idc != Av2ChromaFormat::Monochrome)
            {
                return Err(Problem::QuantizationMatrixPlanes(level).at(record.offset));
            }
            // The all-level reset sets both layer IDs to -1. An individual
            // default still has the IDs of its defining OBU.
            if !update.is_reset() && !seq.allows_reference(header, source.obu.header()) {
                return Err(Problem::QuantizationMatrixLayer(level).at(record.offset));
            }
            requires_prior |= source.origin == Origin::InBand && self.protected & bit == 0;
            sources.push((level, source.clone()));
        }
        Ok(Bindings {
            sources: sources.into_boxed_slice(),
            requires_prior,
        })
    }
}

// Other entries sharing an OBU do not affect this level's lifetime.
fn same_definition(previous: &Parameter, new: &Parameter, level: u8) -> bool {
    let a = previous.obu.quantization_matrix().expect("QM OBU");
    let b = new.obu.quantization_matrix().expect("QM OBU");
    a.qm_chroma_info_present_flag == b.qm_chroma_info_present_flag
        && a.is_reset() == b.is_reset()
        && (a.is_reset() || same_layer(previous.obu.header(), new.obu.header()))
        && a.matrix(level) == b.matrix(level)
}
