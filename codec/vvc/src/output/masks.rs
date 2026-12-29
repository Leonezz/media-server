//! H.274 §8.33.2. An OMI's persistence, last explicit per-picture update
//! and first occurrence of an object have three distinct lifetimes. Only
//! actual output advances these histories. No NAL or label is retained.
use super::{OutputError, OutputResult, VvcOrderSignal};
use crate::{
    VvcLayerId,
    access::{MaskGeometry, MaskInput},
};
use codec_h26x::{
    VvcAuxiliaryId, VvcLayerRole, VvcObjectMaskBounds, VvcObjectMaskRef, VvcObjectMasks,
    VvcSeiMessages,
};
use std::{collections::HashMap, sync::Arc};

/// Source of a whole-picture declaration, in the stream observed by the DPB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcMaskSource<T> {
    /// Original target picture, even for an inherited or delayed declaration.
    pub id: T,
    /// Index in that picture's entire AU, not the PU. A different layer
    /// can carry the scalable nesting message.
    pub nal: usize,
    /// Logical payload byte offset within that NAL's RBSP.
    pub rbsp_offset: u32,
}

impl<T> VvcMaskSource<T> {
    fn conflict(self, reason: &'static str) -> OutputError<T> {
        OutputError::Signal {
            id: self.id,
            signal: VvcOrderSignal::ObjectMask(self.nal),
            reason,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VvcMaskOutput<T> {
    /// Picture actually released. May differ from source.id.
    pub id: T,
    /// Local OMI or the persistent declaration effective at this release.
    pub source: VvcMaskSource<T>,
    pub state: VvcMaskState<T>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VvcMaskState<T> {
    /// Mask pictures in SDI association order (Eq. 110), including any
    /// auxiliary layers absent in this particular AU.
    Applied(Arc<[VvcMaskPicture<T>]>),
    Cancelled,
    /// No applicable object mask layer or no associated auxiliary picture.
    Ignored,
    /// Incomplete scope or missing context prevents a whole-picture claim.
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VvcMaskPicture<T> {
    pub layer_id: VvcLayerId,
    /// Last explicit update for this auxiliary index, if known. Independent
    /// of whether that OMI persisted to the current picture.
    pub update: Option<VvcMaskSource<T>>,
    /// Some(empty) is an explicit empty mask list. None means unavailable
    /// history or omitted identity detail, never an inferred empty update.
    pub objects: Option<Arc<[VvcMaskIdentity<T>]>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcMaskIdentity<T> {
    /// Eq. (111), including the auxiliary index, not its layer ID.
    pub mask_id: u32,
    /// Proven start of this object. A cancellation or missing history
    /// breaks the proof even if the same numeric identifier recurs.
    pub origin: Option<VvcMaskSource<T>>,
}

// One quota for queued IDs and sparse history across all layers, including
// retired CLVSs. A retained history ID backs at most one current object.
// The descriptor table itself is bounded by the 10-bit auxiliary count per
// CLVS or queued update. Unchanged output events share both levels of Arc.
#[derive(Clone, Debug, Default)]
pub(super) struct Budget(usize);

impl Budget {
    fn reserve(&mut self, n: usize) -> bool {
        if n > VvcSeiMessages::MAX_LAYER_TARGETS - self.0 {
            return false;
        }
        self.0 += n;
        true
    }
}

#[derive(Debug)]
struct Objects {
    bounds: VvcObjectMaskBounds,
    ids: Option<Box<[(u32, bool)]>>,
}

#[derive(Debug)]
struct Plane {
    layer_id: VvcLayerId,
    update: Option<Objects>,
}

#[derive(Debug)]
enum Action {
    Cancel,
    Set {
        persistent: bool,
        planes: Box<[Plane]>,
    },
    Ignore,
    // Locally ignored. The output of a later picture could bring back
    // a mask layer, but no active format was established by this AU.
    Unbound(u64),
    Unknown,
}

#[derive(Clone, Debug)]
pub(super) struct Queued {
    layer: VvcLayerId,
    present: u64,
    geometry: MaskGeometry,
    local: Option<(usize, u32, Arc<Action>)>,
}

pub(super) fn tracks(input: MaskInput<'_>, layer: VvcLayerId) -> bool {
    input.signal.is_some()
        || input
            .sdi
            .is_some_and(|sdi| sdi.object_mask_layers(layer.get()).next().is_some())
}

impl Action {
    fn capture(input: MaskInput<'_>, layer: VvcLayerId, budget: &mut Budget) -> Self {
        let Some(sdi) = input.sdi else {
            return if input.known_absent {
                Self::Ignore
            } else {
                Self::Unknown
            };
        };
        if sdi.auxiliary_layers(VvcAuxiliaryId::ObjectMask) == 0 {
            return Self::Ignore;
        }
        if !matches!(
            sdi.layer_role(layer.get()),
            VvcLayerRole::Known(VvcAuxiliaryId::Primary)
        ) {
            return Self::Unknown;
        }
        let layers = sdi.object_mask_layers(layer.get());
        let Some((_, _, Some(signal))) = input.signal else {
            return Self::Unknown;
        };
        if matches!(signal, VvcObjectMaskRef::Cancelled) {
            return Self::Cancel;
        }
        let layers: Vec<_> = layers
            .map(|id| VvcLayerId::try_from(id).expect("six-bit SDI layer"))
            .collect();
        let (count, persistent) = match signal {
            VvcObjectMaskRef::Detail(info) => (info.pictures.len(), info.omi_persistence_flag),
            VvcObjectMaskRef::Summary(info) => (info.pictures.len(), info.persistence),
            VvcObjectMaskRef::Cancelled => unreachable!(),
        };
        let targets = layers.iter().fold(0u64, |mask, id| mask | (1 << id.get()));
        if targets & input.layers == 0 {
            return if persistent && targets != 0 {
                Self::Unbound(targets)
            } else {
                Self::Ignore
            };
        }
        if count != layers.len() {
            return Self::Unknown;
        }
        let planes = layers
            .into_iter()
            .enumerate()
            .map(|(i, layer_id)| {
                let update = match signal {
                    VvcObjectMaskRef::Detail(info) => info.pictures[i].as_ref().map(|pic| {
                        let ids = match &pic.masks {
                            VvcObjectMasks::Explicit(values) if budget.reserve(values.len()) => {
                                Some(
                                    values
                                        .iter()
                                        .enumerate()
                                        .map(|(j, mask)| {
                                            (
                                                info.mask_id(i, j).expect("retained mask"),
                                                mask.omi_mask_id_new_object_flag,
                                            )
                                        })
                                        .collect(),
                                )
                            }
                            _ => None,
                        };
                        Objects {
                            ids,
                            bounds: pic.masks.bounds(),
                        }
                    }),
                    VvcObjectMaskRef::Summary(info) => {
                        info.pictures[i].map(|bounds| Objects { bounds, ids: None })
                    }
                    VvcObjectMaskRef::Cancelled => unreachable!(),
                };
                Plane { layer_id, update }
            })
            .collect();
        Self::Set { persistent, planes }
    }
}

impl Queued {
    pub(super) fn capture(input: MaskInput<'_>, layer: VvcLayerId, budget: &mut Budget) -> Self {
        Self {
            layer,
            present: input.layers,
            geometry: input.geometry.cloned().unwrap_or_default(),
            local: input.signal.map(|(nal, offset, _)| {
                (nal, offset, Arc::new(Action::capture(input, layer, budget)))
            }),
        }
    }

    pub(super) fn release<T: Copy>(
        self,
        id: T,
        history: &mut Option<Box<History<T>>>,
        budget: &mut Budget,
        events: &mut Vec<VvcMaskOutput<T>>,
    ) -> OutputResult<T, ()> {
        let (source, state) = if let Some((nal, rbsp_offset, action)) = self.local {
            let source = VvcMaskSource {
                id,
                nal,
                rbsp_offset,
            };
            let h = history.get_or_insert_with(Default::default);
            let state = match &*action {
                Action::Set { persistent, planes } => {
                    h.apply(source, planes, budget)?;
                    h.active = persistent.then_some(Persistent::Applied(source));
                    h.output(self.layer, self.present, &self.geometry, source)?
                }
                Action::Cancel => {
                    h.active = None;
                    // A cancel ends continuity, not the CLVS membership
                    // test or the binding to an earlier explicit update.
                    h.epoch = Arc::new(());
                    h.cancelled = true;
                    VvcMaskState::Cancelled
                }
                Action::Ignore | Action::Unbound(_) | Action::Unknown => {
                    h.retire(budget);
                    **h = History {
                        incomplete: true,
                        ..Default::default()
                    };
                    if let Action::Unbound(targets) = *action {
                        h.active = Some(Persistent::Unbound(source, targets));
                    }
                    if matches!(*action, Action::Ignore | Action::Unbound(_)) {
                        VvcMaskState::Ignored
                    } else {
                        VvcMaskState::Unknown
                    }
                }
            };
            h.signalled = true;
            (source, state)
        } else {
            let Some(h) = history else { return Ok(()) };
            match h.active {
                None => return Ok(()),
                Some(Persistent::Applied(source)) => (
                    source,
                    h.output(self.layer, self.present, &self.geometry, source)?,
                ),
                Some(Persistent::Unbound(source, targets)) => (
                    source,
                    if targets & self.present == 0 {
                        VvcMaskState::Ignored
                    } else {
                        VvcMaskState::Unknown
                    },
                ),
            }
        };
        events.push(VvcMaskOutput { id, source, state });
        Ok(())
    }
}

// The identity epoch changes only on cancellation. Keep prior membership
// even then. A CLVS can span many updates, so store no chain of old OMIs.
#[derive(Clone, Debug)]
struct Origin<T> {
    epoch: Arc<()>,
    source: Option<VvcMaskSource<T>>,
}

#[derive(Clone, Debug)]
struct PlaneHistory<T> {
    bounds: Option<VvcObjectMaskBounds>,
    incomplete: bool,
    ids: Option<Arc<HashMap<u32, Origin<T>>>>,
}

impl<T: Copy> PlaneHistory<T> {
    fn len(&self) -> usize {
        self.ids.as_ref().map_or(0, |m| m.len())
    }

    fn replace(
        &mut self,
        source: VvcMaskSource<T>,
        epoch: &Arc<()>,
        update: &Objects,
        budget: &mut Budget,
    ) -> OutputResult<T, Option<Arc<[VvcMaskIdentity<T>]>>> {
        self.bounds = Some(update.bounds);
        if !self.incomplete && self.len() == 0 && update.bounds.has_continuation {
            return Err(source.conflict("first object mask in output order is not new"));
        }
        let Some(ids) = &update.ids else {
            if update.bounds.count == 0 {
                return Ok(Some(Arc::from([])));
            }
            // Do not connect identities through missing detail. A new
            // explicit start can still establish a fresh identity.
            budget.0 -= self.len();
            self.ids = None;
            self.incomplete = true;
            return Ok(None);
        };
        let mut objects = Vec::with_capacity(ids.len());
        for &(mask_id, new) in ids {
            let prior = self.ids.as_ref().and_then(|ids| ids.get(&mask_id));
            if !new && !self.incomplete && prior.is_none() {
                return Err(source.conflict("first object mask in output order is not new"));
            }
            let origin = if new {
                Some(source)
            } else {
                prior
                    .filter(|p| Arc::ptr_eq(&p.epoch, epoch))
                    .and_then(|p| p.source)
            };
            // The queued slot becomes a history slot only for a new key.
            if prior.is_some() {
                budget.0 -= 1;
            }
            if new || prior.is_none() {
                Arc::make_mut(self.ids.get_or_insert_with(Default::default)).insert(
                    mask_id,
                    Origin {
                        epoch: epoch.clone(),
                        source: origin,
                    },
                );
            }
            objects.push(VvcMaskIdentity { mask_id, origin });
        }
        Ok(Some(objects.into()))
    }
}

#[derive(Clone, Copy, Debug)]
enum Persistent<T> {
    Applied(VvcMaskSource<T>),
    Unbound(VvcMaskSource<T>, u64),
}

#[derive(Clone, Debug)]
pub(super) struct History<T> {
    signalled: bool,
    incomplete: bool,
    cancelled: bool,
    epoch: Arc<()>,
    active: Option<Persistent<T>>,
    pictures: Arc<[VvcMaskPicture<T>]>,
    planes: Vec<PlaneHistory<T>>,
}

impl<T> Default for History<T> {
    fn default() -> Self {
        Self {
            signalled: false,
            incomplete: false,
            cancelled: false,
            epoch: Arc::new(()),
            active: None,
            pictures: Arc::from([]),
            planes: Vec::new(),
        }
    }
}

impl<T: Copy> History<T> {
    pub(super) fn retire(&self, budget: &mut Budget) {
        budget.0 -= self.planes.iter().map(PlaneHistory::len).sum::<usize>();
    }

    fn apply(
        &mut self,
        source: VvcMaskSource<T>,
        updates: &[Plane],
        budget: &mut Budget,
    ) -> OutputResult<T, ()> {
        if !self.signalled && updates.iter().any(|u| u.update.is_none()) {
            return Err(source.conflict("first OMI in output order inherits an auxiliary mask"));
        }
        if self.planes.is_empty() {
            self.pictures = updates
                .iter()
                .map(|u| VvcMaskPicture {
                    layer_id: u.layer_id,
                    update: None,
                    objects: None,
                })
                .collect();
            self.planes.resize_with(updates.len(), || PlaneHistory {
                bounds: None,
                incomplete: self.incomplete,
                ids: None,
            });
        } else if self
            .pictures
            .iter()
            .map(|picture| picture.layer_id)
            .ne(updates.iter().map(|update| update.layer_id))
        {
            // A public output tracker can receive AUs from separate assemblers.
            return Err(source.conflict("OMI auxiliary layers changed within a CLVS"));
        }
        // The assembler validated a single SDI mapping and format for
        // this CLVS. Copy descriptors only if a previous output owns them.
        for (i, update) in updates.iter().enumerate() {
            let Some(objects) = &update.update else {
                // Only strip continuity if a later OMI actually reuses
                // these IDs. Preserve the original explicit update.
                if self.cancelled
                    && self.pictures[i]
                        .objects
                        .as_ref()
                        .is_some_and(|m| m.iter().any(|o| o.origin.is_some()))
                    && let Some(ids) = &mut Arc::make_mut(&mut self.pictures)[i].objects
                {
                    for object in Arc::make_mut(ids) {
                        object.origin = None;
                    }
                }
                continue;
            };
            let picture = &mut Arc::make_mut(&mut self.pictures)[i];
            picture.update = Some(source);
            picture.objects = self.planes[i].replace(source, &self.epoch, objects, budget)?;
        }
        self.cancelled = false;
        Ok(())
    }

    fn output(
        &self,
        primary: VvcLayerId,
        present: u64,
        geometry: &MaskGeometry,
        source: VvcMaskSource<T>,
    ) -> OutputResult<T, VvcMaskState<T>> {
        if !self
            .pictures
            .iter()
            .any(|p| present & (1 << p.layer_id.get()) != 0)
        {
            return Ok(VvcMaskState::Ignored);
        }
        for (pic, plane) in self.pictures.iter().zip(&self.planes) {
            geometry
                .check(primary, pic.layer_id, plane.bounds)
                .map_err(|reason| pic.update.unwrap_or(source).conflict(reason))?;
        }
        Ok(VvcMaskState::Applied(self.pictures.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_history_cannot_be_rebound_to_different_auxiliary_layers() {
        let mut history = History::default();
        let mut budget = Budget::default();
        let source = VvcMaskSource {
            id: 1u8,
            nal: 2,
            rbsp_offset: 3,
        };
        let plane = |layer: u8| Plane {
            layer_id: VvcLayerId::try_from(layer).unwrap(),
            update: Some(Objects {
                bounds: VvcObjectMaskBounds::default(),
                ids: None,
            }),
        };
        history.apply(source, &[plane(1)], &mut budget).unwrap();
        for updates in [vec![plane(2)], vec![plane(1), plane(2)]] {
            assert!(history.apply(source, &updates, &mut budget).is_err());
        }
        history.apply(source, &[plane(1)], &mut budget).unwrap();
    }

    #[test]
    fn queued_and_retired_histories_share_one_identity_quota() {
        let max = VvcSeiMessages::MAX_LAYER_TARGETS;
        let mut budget = Budget::default();
        assert!(budget.reserve(max - 1));
        let source = VvcMaskSource {
            id: 3,
            nal: 5,
            rbsp_offset: 2,
        };
        let epoch = Arc::new(());
        let mut plane = PlaneHistory {
            bounds: None,
            incomplete: false,
            ids: None,
        };
        let explicit = |budget: &mut Budget, new: bool| Objects {
            bounds: VvcObjectMaskBounds {
                count: 1,
                has_continuation: !new,
                ..Default::default()
            },
            ids: budget
                .reserve(1)
                .then(|| vec![(17, new)].into_boxed_slice()),
        };
        let last = explicit(&mut budget, true);
        let omitted = explicit(&mut budget, true);
        assert_eq!(budget.0, max);
        assert!(omitted.ids.is_none());
        let identity = plane
            .replace(source, &epoch, &last, &mut budget)
            .unwrap()
            .unwrap();
        assert_eq!(identity[0].origin, Some(source));
        assert_eq!(budget.0, max);
        assert!(
            plane
                .replace(source, &epoch, &omitted, &mut budget)
                .unwrap()
                .is_none()
        );
        assert_eq!(budget.0, max - 1);
        let unknown = explicit(&mut budget, false);
        let identity = plane
            .replace(source, &epoch, &unknown, &mut budget)
            .unwrap()
            .unwrap();
        assert_eq!(identity[0].origin, None);
        let history = History {
            planes: vec![plane],
            ..Default::default()
        };
        history.retire(&mut budget);
        assert_eq!(budget.0, max - 1);
    }
}
