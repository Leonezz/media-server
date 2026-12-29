//! H.274 §§8.9, 8.10 and 8.13. Only a present picture has a local
//! declaration. The CLVS state may outlive the AU containing its source.
use super::{Source, bit, targets::Targets, transfer::Active};
use crate::VvcLayerId;
use codec_h26x::{ContentLight, MasteringDisplay, VvcAmbientViewing};

/// Static display declarations known at assembly time for one picture.
/// The values retain the signalled codes and units, including unspecified codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VvcLighting {
    /// Proven CLVS boundary for this layer. An isolated inter picture with
    /// external parameter sets cannot establish such a boundary.
    pub starts_clvs: bool,
    /// Mastering display colour volume, required on the first picture if present.
    pub mastering_display: VvcLightingSignal<MasteringDisplay>,
    /// Bounds for the entire CLVS. A first declaration may arrive late.
    /// Earlier immutable AUs expose only the information then available.
    pub content_light: VvcLightingSignal<ContentLight>,
    /// Ambient viewing environment, required on an initial IRAP if present.
    pub ambient_viewing: VvcLightingSignal<VvcAmbientViewing>,
}

/// A full-picture declaration and evidence local to this AU. A partial
/// repetition can coexist with a full-picture value established earlier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VvcLightingSignal<T> {
    value: Option<T>,
    source: Option<(usize, u32)>,
    whole: bool,
}

impl<T: Copy> VvcLightingSignal<T> {
    /// Known whole-picture value in decoding order, possibly inherited.
    pub fn value(&self) -> Option<T> {
        self.value
    }
    /// Whole-picture declaration in this AU, including identical repetitions.
    pub fn update(&self) -> Option<(usize, u32)> {
        self.source.filter(|_| self.whole)
    }
    /// Local declaration, including partial scope. The index addresses the
    /// entire AU's units() and the offset addresses the logical RBSP payload.
    /// A physical AU supplies the coordinates before filtering or rewriting.
    pub fn source(&self) -> Option<(usize, u32)> {
        self.source
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Values {
    pub mastering: Active<MasteringDisplay>,
    pub content: Active<ContentLight>,
    pub ambient: Active<VvcAmbientViewing>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Local {
    mastering: Targets<()>,
    content: Targets<()>,
    ambient: Targets<()>,
}

#[derive(Clone, Copy)]
pub(super) enum Declaration {
    Mastering(MasteringDisplay),
    Content(ContentLight),
    Ambient(VvcAmbientViewing),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::access) struct Lighting {
    pub(super) present: u64,
    pub(super) starts: u64,
    pub(super) active: Values,
    local: Option<Box<Local>>,
}

impl Lighting {
    pub(super) fn new(present: u64) -> Self {
        Self {
            present,
            starts: 0,
            active: Values::default(),
            local: None,
        }
    }

    pub(super) fn insert(&mut self, layers: u64, whole: u64, source: Source, info: Declaration) {
        let local = self.local.get_or_insert_with(|| {
            Box::new(Local {
                mastering: Targets::new(self.present),
                content: Targets::new(self.present),
                ambient: Targets::new(self.present),
            })
        });
        let records = match info {
            Declaration::Mastering(_) => &mut local.mastering,
            Declaration::Content(_) => &mut local.content,
            Declaration::Ambient(_) => &mut local.ambient,
        };
        records.insert(layers, whole, source, ());
    }

    pub(super) fn heap_bytes(&self) -> usize {
        self.active.mastering.heap_bytes()
            + self.active.content.heap_bytes()
            + self.active.ambient.heap_bytes()
            + self.local.as_ref().map_or(0, |local| {
                size_of::<Local>()
                    + local.mastering.retained_heap_bytes()
                    + local.content.retained_heap_bytes()
                    + local.ambient.retained_heap_bytes()
            })
    }

    pub(in crate::access) fn get(&self, layer: VvcLayerId, physical: bool) -> VvcLighting {
        let local = self.local.as_deref();
        let present = self.present & bit(layer) != 0;
        VvcLighting {
            starts_clvs: self.starts & bit(layer) != 0,
            mastering_display: signal(
                present,
                layer,
                physical,
                &self.active.mastering,
                local.map(|s| &s.mastering),
            ),
            content_light: signal(
                present,
                layer,
                physical,
                &self.active.content,
                local.map(|s| &s.content),
            ),
            ambient_viewing: signal(
                present,
                layer,
                physical,
                &self.active.ambient,
                local.map(|s| &s.ambient),
            ),
        }
    }
}

fn signal<T: Copy>(
    present: bool,
    layer: VvcLayerId,
    physical: bool,
    active: &Active<T>,
    local: Option<&Targets<()>>,
) -> VvcLightingSignal<T> {
    VvcLightingSignal {
        value: if present { active.get(layer) } else { None },
        source: local.and_then(|s| s.source(layer, physical)),
        whole: local.is_some_and(|s| s.whole & bit(layer) != 0),
    }
}
