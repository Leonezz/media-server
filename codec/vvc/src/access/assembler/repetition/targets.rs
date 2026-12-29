//! Local bindings for metadata whose persistence advances at DPB output.
//! A record is always relative to the target picture's entire AU.
use super::{MaskInput, SdiBinding, Source, bit};
use crate::{VvcLayerId, VvcNalUnit, VvcSyntax, access::VvcConfig};
use codec_h26x::{SeiPayload, VvcAnnotatedRegionsRef, VvcSeiMessages};

/// A missing update differs from a present one of uncertain scope.
#[derive(Clone, Copy, Default)]
pub(crate) struct OutputSignals<'a> {
    pub masks: MaskInput<'a>,
    pub regions: Option<(usize, u32, Option<VvcAnnotatedRegionsRef<'a>>)>,
    pub cropped_grid: (u32, u32),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::access) struct PictureTargets {
    pub(in crate::access) masks: Targets,
    pub(in crate::access) regions: Targets,
}

impl PictureTargets {
    pub(super) fn new(present: u64) -> Self {
        Self {
            masks: Targets::new(present),
            regions: Targets::new(present),
        }
    }

    pub(in crate::access) fn retained_heap_bytes(&self) -> usize {
        self.masks.retained_heap_bytes() + self.regions.retained_heap_bytes()
    }

    pub(in crate::access) fn signals<'a, T>(
        &self,
        config: &VvcConfig,
        units: &'a [(VvcNalUnit, T)],
        sdi: &'a SdiBinding,
    ) -> OutputSignals<'a> {
        let layer = config.layer_id();
        OutputSignals {
            masks: MaskInput {
                layers: self.masks.layers,
                geometry: None,
                sdi: sdi.value.as_ref(),
                known_absent: sdi.known_absent,
                signal: self
                    .masks
                    .signal(layer, units, VvcSeiMessages::object_mask_at),
            },
            regions: self
                .regions
                .signal(layer, units, VvcSeiMessages::annotated_regions_at),
            cropped_grid: super::regions::cropped_grid(config),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::access) struct Targets {
    layers: u64,
    seen: u64,
    whole: u64,
    records: Vec<(u64, Source, SeiPayload)>,
}

impl Targets {
    pub(super) fn new(layers: u64) -> Self {
        Self {
            layers,
            ..Self::default()
        }
    }

    pub(super) fn insert(&mut self, layers: u64, whole: u64, source: Source, header: SeiPayload) {
        let layers = layers & self.layers;
        let whole = whole & self.layers;
        let fresh = (whole & !self.whole) | (layers & !self.seen);
        self.whole |= whole;
        self.seen |= layers;
        // D.2.2 also checks agreement. A first whole-picture declaration
        // supersedes partial coverage. At most two records per VCL layer.
        if fresh != 0 {
            self.records.push((fresh, source, header));
        }
    }

    fn record(&self, layer: VvcLayerId) -> Option<(Source, SeiPayload)> {
        let bit = bit(layer);
        self.records
            .iter()
            .rev()
            .find(|r| r.0 & bit != 0)
            .map(|r| (r.1, r.2))
    }

    pub(in crate::access) fn update(
        &self,
        layer: VvcLayerId,
        physical: bool,
    ) -> Option<(usize, u32)> {
        if self.whole & bit(layer) == 0 {
            return None;
        }
        let (source, _) = self.record(layer)?;
        Some((
            if physical { source.raw } else { source.kept },
            source.offset,
        ))
    }

    fn signal<'a, T, V>(
        &self,
        layer: VvcLayerId,
        units: &'a [(VvcNalUnit, T)],
        at: impl FnOnce(&'a VvcSeiMessages, SeiPayload, u32) -> Option<V>,
    ) -> Option<(usize, u32, Option<V>)> {
        let (source, header) = self.record(layer)?;
        let value = match units[source.kept].0.syntax() {
            VvcSyntax::Sei(messages) if self.whole & bit(layer) != 0 => {
                at(messages, header, source.offset)
            }
            _ => None,
        };
        Some((source.kept, source.offset, value))
    }

    fn retained_heap_bytes(&self) -> usize {
        self.records.capacity() * size_of::<(u64, Source, SeiPayload)>()
    }
}
