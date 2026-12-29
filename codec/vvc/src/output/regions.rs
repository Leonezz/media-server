//! H.274 §8.18. A message supplies deltas in syntax order. Apply them
//! in picture output order, with a separate namespace per layer of the
//! CVS. Unlike a field pair, this table does not end at a layer-only IRAP.
use super::{OutputError, OutputResult, VvcOrderSignal, VvcSeiSource};
use crate::{
    VvcLayerId,
    access::{MAX_DPB_PICTURES, OutputSignals},
};
use codec_h26x::{
    VvcAnnotatedRegionsRef, VvcRegionBox, VvcRegionBoxUpdate, VvcRegionFormat, VvcRegionObject,
    VvcSeiMessages,
};
use std::{collections::BTreeMap, sync::Arc};

/// An update's exact position within the declaration. Repeated IDs are
/// allowed. Use the ordinal in labels.updates or objects, not the ID, to
/// recover the original label text, language or object fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcRegionSource<T> {
    pub message: VvcSeiSource<T>,
    pub update: u8,
}

/// ObjectTracked, its label assignment and its box have independent
/// origins. A label ID can exist without an assigned string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcTrackedObject<T> {
    pub source: VvcRegionSource<T>,
    pub label: Option<(u8, VvcRegionSource<T>)>,
    /// In SubWidthC/SubHeightC units, relative to this picture's crop.
    pub bounding_box: Option<(VvcRegionBox, VvcRegionSource<T>)>,
}

/// An immutable snapshot. Neither the label strings nor their carrier
/// NALs are retained. Unchanged pictures share the same allocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VvcRegions<T> {
    pub format: VvcRegionFormat,
    /// Assigned labels only, including explicit empty strings.
    pub labels: BTreeMap<u8, VvcRegionSource<T>>,
    tracks: BTreeMap<u8, (bool, VvcTrackedObject<T>)>,
}

impl<T> VvcRegions<T> {
    /// All currently tracked objects in ascending object-ID order.
    pub fn objects(&self) -> impl Iterator<Item = (u8, &VvcTrackedObject<T>)> {
        self.tracks
            .iter()
            .filter_map(|(&id, (tracked, obj))| tracked.then_some((id, obj)))
    }

    pub fn object(&self, id: u8) -> Option<&VvcTrackedObject<T>> {
        let (tracked, obj) = self.tracks.get(&id)?;
        tracked.then_some(obj)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VvcRegionsState<T> {
    Applied(Arc<VvcRegions<T>>),
    Cancelled,
    /// Subpicture scope or omitted detail breaks whole-picture knowledge.
    /// Only an explicit full cancellation or a CVS boundary re-establishes
    /// a known empty table.
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VvcRegionsOutput<T> {
    /// The released picture. Can differ from source.id.
    pub id: T,
    /// Most recent applicable update in output order.
    pub source: VvcSeiSource<T>,
    pub state: VvcRegionsState<T>,
}

// Each layer holds at most two tables of 256 IDs. The DPB limit is
// shared across layers. An AU can add only one PU per layer, so only
// the old DPB can contribute extra output versions to the same batch.
// Include queued deltas, those old snapshots and a transient copy on
// write. Previously returned batches own their Arc references.
const _: () = {
    let layers = VvcLayerId::MAX_ASSIGNED as usize + 1;
    let records = 2 * (u8::MAX as usize + 1);
    assert!(
        (layers + 2 * MAX_DPB_PICTURES as usize + 1) * records <= VvcSeiMessages::MAX_LAYER_TARGETS
    );
};

#[derive(Debug)]
struct Changes {
    format: VvcRegionFormat,
    labels: Box<[(u8, bool)]>,
    objects: Box<[VvcRegionObject]>,
}

#[derive(Clone, Debug)]
enum Action {
    Cancel,
    Unknown,
    Update(Arc<Changes>),
}

#[derive(Clone, Debug, Default)]
pub(super) struct Queued {
    grid: (u32, u32),
    local: Option<(usize, u32, Action)>,
}

impl Queued {
    pub(super) fn capture(signals: OutputSignals<'_>) -> Self {
        let local = signals.regions.map(|(nal, offset, info)| {
            let action = match info {
                None | Some(VvcAnnotatedRegionsRef::Summary(_)) => Action::Unknown,
                Some(VvcAnnotatedRegionsRef::Cancelled) => Action::Cancel,
                Some(VvcAnnotatedRegionsRef::Detail(info)) => Action::Update(Arc::new(Changes {
                    format: info.summary().format,
                    labels: info
                        .labels
                        .iter()
                        .flat_map(|l| l.updates.iter())
                        .map(|u| (u.ar_label_idx, u.ar_label.is_some()))
                        .collect(),
                    objects: info.objects.clone(),
                })),
            };
            (nal, offset, action)
        });
        Self {
            grid: signals.cropped_grid,
            local,
        }
    }
}

impl<T: Copy> VvcRegions<T> {
    fn apply(&mut self, message: VvcSeiSource<T>, changes: &Changes) {
        // Each list has at most 255 entries (§8.18.2).
        let source = |i| VvcRegionSource {
            message,
            update: i as u8,
        };
        for (i, &(id, assigned)) in changes.labels.iter().enumerate() {
            if assigned {
                self.labels.insert(id, source(i));
            } else {
                self.labels.remove(&id);
            }
        }
        for (i, obj) in changes.objects.iter().enumerate() {
            let id = obj.ar_object_idx;
            let Some(update) = obj.update else {
                // §8.18.1 changes only ObjectTracked here. A later update
                // can infer the label ID and box in the same CVS.
                if let Some((tracked, _)) = self.tracks.get_mut(&id) {
                    *tracked = false;
                }
                continue;
            };
            let source = source(i);
            let (tracked, obj) = self.tracks.entry(id).or_insert_with(|| {
                (
                    true,
                    VvcTrackedObject {
                        source,
                        label: None,
                        bounding_box: None,
                    },
                )
            });
            *tracked = true;
            obj.source = source;
            if let Some(label) = update.ar_object_label_idx {
                obj.label = Some((label, source));
            }
            match update.bounding_box {
                VvcRegionBoxUpdate::Inherit => {}
                VvcRegionBoxUpdate::Cancel => obj.bounding_box = None,
                VvcRegionBoxUpdate::Set(rect) => obj.bounding_box = Some((rect, source)),
            }
        }
    }

    fn check(&self, grid: (u32, u32)) -> OutputResult<T, ()> {
        for (_, object) in self.objects() {
            if let Some((rect, source)) = object.bounding_box {
                let (width, height) = rect.minimum_size();
                if width > grid.0 || height > grid.1 {
                    return Err(OutputError::Signal {
                        id: source.message.id,
                        signal: VvcOrderSignal::AnnotatedRegions(source.message.nal),
                        reason: "inherited annotated region exceeds the cropped picture",
                    });
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub(super) struct Histories<T> {
    layers: BTreeMap<u8, (VvcSeiSource<T>, VvcRegionsState<T>)>,
}

impl<T> Default for Histories<T> {
    fn default() -> Self {
        Self {
            layers: BTreeMap::new(),
        }
    }
}

impl<T: Copy> Histories<T> {
    pub(super) fn clear(&mut self) {
        self.layers.clear();
    }

    pub(super) fn release(
        &mut self,
        layer: VvcLayerId,
        id: T,
        queued: Queued,
        events: &mut Vec<VvcRegionsOutput<T>>,
    ) -> OutputResult<T, ()> {
        let layer = layer.get();
        if let Some((nal, rbsp_offset, action)) = queued.local {
            let source = VvcSeiSource {
                id,
                nal,
                rbsp_offset,
            };
            match action {
                Action::Cancel => {
                    self.layers.remove(&layer);
                    events.push(VvcRegionsOutput {
                        id,
                        source,
                        state: VvcRegionsState::Cancelled,
                    });
                    return Ok(());
                }
                Action::Unknown => {
                    self.layers
                        .insert(layer, (source, VvcRegionsState::Unknown));
                }
                Action::Update(changes) => {
                    let (last, state) = self.layers.entry(layer).or_insert_with(|| {
                        let table = VvcRegions {
                            format: changes.format,
                            labels: BTreeMap::new(),
                            tracks: BTreeMap::new(),
                        };
                        (source, VvcRegionsState::Applied(Arc::new(table)))
                    });
                    *last = source;
                    if let VvcRegionsState::Applied(table) = state
                        && !(changes.labels.is_empty() && changes.objects.is_empty())
                    {
                        Arc::make_mut(table).apply(source, &changes);
                    }
                }
            }
        }

        if let Some((source, state)) = self.layers.get(&layer) {
            if let VvcRegionsState::Applied(table) = state {
                table.check(queued.grid)?;
            }
            events.push(VvcRegionsOutput {
                id,
                source: *source,
                state: state.clone(),
            });
        }
        Ok(())
    }
}
