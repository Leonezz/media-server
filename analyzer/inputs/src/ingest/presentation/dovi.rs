//! Prior declarations in record and unit order. A producer belongs to
//! one track. Its active state can be reset without rewriting earlier reads.
#[cfg(test)]
mod tests;
use analyzer_core::{FieldOrigin, FrameId, SampleDescription, SubUnit};
use codec_av1::{
    metadata::Av1Metadata,
    obu::{Av1Obu, Av1ObuExtensionHeader},
};
use codec_video_metadata::{
    ProviderData,
    dovi::{
        MappingId, Rpu, VdrData,
        display::{Display, MetadataId},
        mapping::{Mapping, Pieces},
    },
};
use imbl::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Layer {
    HevcBase,
    Av1(Option<Av1ObuExtensionHeader>),
}

#[derive(Debug, Default, Clone)]
struct Active {
    mappings: HashMap<MappingId, FieldOrigin>,
    signals: HashMap<MetadataId, FieldOrigin>,
}

/// References are exact. Neither a default ID nor a more recent declaration
/// at some other ID can serve as evidence for the signalled one.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Sources {
    pub mapping: Option<(MappingId, FieldOrigin)>,
    pub signal: Option<(MetadataId, FieldOrigin)>,
    pub current: Option<(MetadataId, FieldOrigin)>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Description {
    #[default]
    Elementary,
    Unsupported,
    Selected {
        index: u32,
        generation: u64,
    },
}

#[derive(Debug, Default, Clone)]
pub(crate) struct History {
    description: Description,
    active: HashMap<Layer, Active>,
    // Keep only resolved references. Missing context is visible from the
    // consumer's grammar even when no index is available.
    reads: HashMap<(FrameId, usize), Sources>,
}

impl History {
    pub(crate) fn at(&self, frame: FrameId, before: usize) -> Sources {
        self.reads
            .get(&(frame, before))
            .copied()
            .unwrap_or_default()
    }

    pub(super) fn reset(&mut self) {
        self.active.clear();
    }

    pub(super) fn begin(&mut self, record: crate::RecordContext<'_>) {
        let key = match record.description {
            None => Description::Elementary,
            Some(SampleDescription {
                supported: false, ..
            }) => Description::Unsupported,
            Some(SampleDescription {
                index, generation, ..
            }) => Description::Selected { index, generation },
        };
        if self.description != key || record.frame.kind == crate::FrameKind::Config {
            self.reset();
        }
        self.description = key;
    }

    pub(super) fn av1(&mut self, unit: &SubUnit, obu: &Av1Obu) {
        if self.description == Description::Unsupported {
            return;
        }
        let layer = Layer::Av1(obu.header.extension);
        // The outer OBU is already delimited. Metadata failure invalidates
        // this layer's evidence, never the surrounding picture assembly.
        let data = match obu.metadata() {
            Ok(Some(Av1Metadata::Registered(data))) => data,
            Ok(_) => return,
            Err(_) => {
                self.active.remove(&layer);
                return;
            }
        };
        if let Some(provider) = data.provider
            && let ProviderData::Dolby(dolby) = provider.data
            && let Some(emdf) = dolby.dolby_vision
        {
            self.commit(
                layer,
                FieldOrigin {
                    frame: unit.frame_id,
                    unit: Some(unit.id),
                    before: unit.byte_range.start,
                },
                emdf.rpu,
            );
        }
    }

    pub(super) fn hevc(&mut self, origin: FieldOrigin, payload: &[u8]) {
        if self.description == Description::Unsupported {
            return;
        }
        match codec_video_metadata::dovi::decode_nalu(payload) {
            Ok(rpu) => self.commit(Layer::HevcBase, origin, rpu),
            Err(_) => self.reset(),
        }
    }

    fn commit(&mut self, layer: Layer, origin: FieldOrigin, rpu: Rpu) {
        let Rpu::Vdr(vdr) = rpu else {
            self.active.remove(&layer);
            return;
        };
        let VdrData::Format18(data) = vdr.header.data else {
            self.active.remove(&layer);
            return;
        };
        let active = self.active.entry(layer).or_default();
        let mut sources = Sources::default();
        match data.mapping {
            Mapping::Previous(reference) => {
                let id = reference.prev_vdr_rpu_id;
                sources.mapping = active.mappings.get(&id).map(|&source| (id, source));
            }
            Mapping::Inline(mapping) => {
                let id = mapping.vdr_rpu_id;
                if matches!(mapping.pieces, Pieces::Complete(_)) {
                    active.mappings.insert(id, origin);
                } else {
                    active.mappings.remove(&id);
                }
            }
            // Even the ID of a potential replacement is unknown.
            Mapping::MissingSequence { .. } => active.mappings.clear(),
        }
        if let Some(Display::Parsed(metadata)) = data.display {
            let affected = metadata.affected_dm_metadata_id;
            let current = metadata.current_dm_metadata_id;
            if metadata.signal.is_some() {
                active.signals.insert(affected, origin);
            } else {
                sources.signal = active
                    .signals
                    .get(&affected)
                    .map(|&source| (affected, source));
            }
            if current != affected {
                sources.current = active
                    .signals
                    .get(&current)
                    .map(|&source| (current, source));
            }
        } else {
            // Missing display data selects default colour metadata. An
            // unparsed update could have replaced any active signal.
            active.signals.clear();
        }
        if sources.mapping.is_some() || sources.signal.is_some() || sources.current.is_some() {
            self.reads.insert((origin.frame, origin.before), sources);
        }
    }
}
