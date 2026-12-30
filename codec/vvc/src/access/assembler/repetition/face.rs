//! H.274 §8.36. The association of suffix GEFV with GFV is PU-local.
//! Layout inheritance, in contrast, follows decoding order in the layer.
use super::{AuSei, PictureTargets, Source, payload, rbsp};
use crate::{VvcCodecError, VvcCodecResult, VvcLayerId, VvcNalUnit};
use bytes::Bytes;
use codec_h26x::{
    VvcFaceVideoPredictor as Predictor, VvcFaceVideoSignal as Signal, VvcSeiMessages,
};
use std::collections::{BTreeMap, BTreeSet};

mod context;
pub use context::VvcFaceVideoContext;
mod history;
use history::Family;
pub(super) use history::History;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcFaceVideoAssociation {
    /// A GFV declaration, including instances after the first.
    Face,
    /// First matching GFV in this PU. Coordinates are relative to the
    /// whole AU and the logical payload bytes of the specified NAL.
    Associated { nal: usize, rbsp_offset: u32 },
    /// §8.36.2.2 ignores a GEFV with no corresponding GFV in its PU.
    MissingFace,
    /// Reserved ID or network mode.
    Ignored,
    /// Malformed or incomplete evidence.
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcFaceVideoBaseSource {
    /// Distance in AUs observed on this decoding path. Zero includes the
    /// message itself when it declares a new base.
    pub aus_ago: u64,
    /// Index in the original declaring AU, including all preceding PUs.
    pub nal: usize,
    pub rbsp_offset: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcFaceVideoUpdate {
    pub nal: usize,
    pub rbsp_offset: u32,
    pub signal: Signal,
    pub association: VvcFaceVideoAssociation,
    /// Source of this ID's decoding-order layout, when known. It does
    /// not identify a displayed picture or assert network availability.
    pub base: Option<VvcFaceVideoBaseSource>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Binding {
    Face,
    Associated(usize),
    MissingFace,
    Ignored,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Event {
    source: Source,
    signal: Signal,
    layer: VvcLayerId,
    association: Binding,
    base: Option<(u64, Source)>,
}

#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub(super) struct Updates {
    events: Vec<Event>,
    contexts: context::Index,
}

impl Updates {
    pub(super) fn heap_bytes(&self) -> usize {
        self.events.capacity() * size_of::<Event>() + self.contexts.heap_bytes()
    }
}

/// A GFV is carried directly by its own layer. Removing another layer
/// preserves this sequence, but temporal extraction can drop updates.
#[derive(Clone, Copy, Default)]
pub(crate) struct Input<'a> {
    events: &'a [Event],
    pub(crate) starts: bool,
    pub(crate) reduced: bool,
}
impl<'a> Input<'a> {
    pub(crate) fn records(self) -> impl Iterator<Item = (usize, u32, Signal)> + 'a {
        self.events.iter().filter_map(|e| {
            let (nal, offset) = e.source.location(false);
            (matches!(e.association, Binding::Face)
                || matches!(e.signal, Signal::InvalidFace)
                || (matches!(e.signal, Signal::Face { .. }) && e.signal.ignored_base()))
            .then_some((nal, offset, e.signal))
        })
    }
}

impl PictureTargets {
    pub(super) fn face_input(&self, layer: VvcLayerId, reduced: bool) -> Input<'_> {
        // PUs are in physical order. Suffix signals of a PU are contiguous
        // in this index, including when an adjacent layer was dropped.
        let events = &self.face.events;
        let a = events
            .iter()
            .position(|e| e.layer == layer)
            .unwrap_or(events.len());
        let len = events[a..].iter().take_while(|e| e.layer == layer).count();
        Input {
            events: &events[a..a + len],
            starts: self.lighting.starts & super::bit(layer) != 0,
            reduced,
        }
    }

    pub(in crate::access) fn face_video_context(
        &self,
        nal: usize,
        physical: bool,
    ) -> Option<&VvcFaceVideoContext> {
        self.face.contexts.get(nal, physical)
    }
    pub(in crate::access) fn face_video_updates(
        &self,
        layer: VvcLayerId,
        physical: bool,
    ) -> impl Iterator<Item = VvcFaceVideoUpdate> + '_ {
        self.face
            .events
            .iter()
            .filter(move |e| e.layer == layer)
            .map(move |e| {
                let (nal, rbsp_offset) = e.source.location(physical);
                let association = match e.association {
                    Binding::Associated(index) => {
                        let (nal, rbsp_offset) = self.face.events[index].source.location(physical);
                        VvcFaceVideoAssociation::Associated { nal, rbsp_offset }
                    }
                    Binding::Ignored => VvcFaceVideoAssociation::Ignored,
                    Binding::MissingFace => VvcFaceVideoAssociation::MissingFace,
                    Binding::Face => VvcFaceVideoAssociation::Face,
                    Binding::Unknown => VvcFaceVideoAssociation::Unknown,
                };
                let base = e.base.map(|(aus_ago, source)| {
                    let (nal, rbsp_offset) = source.location(physical);
                    VvcFaceVideoBaseSource {
                        aus_ago,
                        nal,
                        rbsp_offset,
                    }
                });
                VvcFaceVideoUpdate {
                    nal,
                    rbsp_offset,
                    signal: e.signal,
                    association,
                    base,
                }
            })
    }
}

#[derive(Default)]
pub(super) struct Pending {
    pub(super) projected: bool,
    records: Vec<(usize, u8, Option<Predictor>)>,
}
type Instance = (u32, u16);
struct Face {
    rank: usize,
    base: bool,
}

#[derive(Default)]
struct Pu {
    // The exact payload is comparable even when the network mode is
    // reserved. Only a usable declaration can supply a layout or association.
    faces: BTreeMap<Instance, (usize, Option<Face>)>,
    last_count: BTreeMap<u32, u16>,
    enhancements: BTreeMap<(u32, Instance), usize>,
    missing: BTreeSet<Instance>,
    last_associated: Option<usize>,
    incomplete: bool,
}

impl Pu {
    fn bind(
        &mut self,
        history: &mut History,
        e: &mut Event,
        index: usize,
        value: usize,
        layout: Option<Predictor>,
    ) -> VvcCodecResult<()> {
        use Binding as A;
        let layer = e.layer.get();
        let Some(instance @ (id, count)) = e.signal.instance() else {
            let family = if matches!(e.signal, Signal::InvalidFace) {
                self.incomplete = true;
                Family::Face
            } else {
                Family::Enhancement
            };
            history.forget(layer, family);
            return Ok(());
        };
        // §§8.36.1.2 and 8.36.2.2 require equal payloads for repeated
        // instances. Check the original identity before discarding a base
        // whose network transport is unknown. Reserved IDs do not bind.
        if !e.signal.ignored() || e.signal.ignored_base() {
            match e.signal {
                Signal::Face { base, .. } => {
                    let face = (!e.signal.ignored()).then_some(Face { rank: index, base });
                    if self.faces.entry(instance).or_insert((value, face)).0 != value {
                        return Err(VvcCodecError::picture(
                            "GFV content differs for the same instance",
                        ));
                    }
                }
                Signal::Enhancement { id, .. } if self.faces.contains_key(&instance) => {
                    if *self.enhancements.entry((id, instance)).or_insert(value) != value {
                        return Err(VvcCodecError::picture(
                            "GEFV content differs for the same association",
                        ));
                    }
                }
                _ => {}
            }
        }
        if e.signal.ignored() {
            if e.signal.ignored_base() {
                match e.signal {
                    Signal::Face { .. } => {
                        history.invalidate(layer, Family::Face, id)?;
                    }
                    // §8.36.2.2 discards a GEFV with no corresponding GFV.
                    Signal::Enhancement { id, .. }
                        if self.faces.contains_key(&instance) || self.incomplete =>
                    {
                        history.invalidate(layer, Family::Enhancement, id)?;
                    }
                    _ => {}
                }
            }
            e.association = A::Ignored;
            return Ok(());
        }
        match e.signal {
            Signal::Face { .. } => {
                if self.missing.contains(&instance) {
                    return Err(VvcCodecError::picture("GFV follows its associated GEFV"));
                }
                if count != 0 && !self.faces.contains_key(&(id, count - 1)) && !self.incomplete {
                    return Err(VvcCodecError::picture(
                        "GFV count lacks a predecessor in its PU",
                    ));
                }

                let last = self.last_count.entry(id).or_default();
                *last = (*last).max(count);
                e.base = history.bind(layer, Family::Face, id, e.source, layout, None)?;
                e.association = A::Face;
            }
            Signal::Enhancement {
                id: enhancement,
                base,
                pupil_max,
                ..
            } => {
                let Some((_, Some(face))) = self.faces.get(&instance) else {
                    if self.incomplete || self.faces.contains_key(&instance) {
                        if base {
                            history.invalidate(layer, Family::Enhancement, enhancement)?;
                        }
                    } else {
                        self.missing.insert(instance);
                        e.association = A::MissingFace;
                    }
                    return Ok(());
                };
                if face.base != base {
                    return Err(VvcCodecError::picture("GEFV and GFV base flags differ"));
                }
                if self.last_count[&id] > count
                    || self.last_associated.is_some_and(|last| last > face.rank)
                {
                    return Err(VvcCodecError::picture("GEFV violates associated GFV order"));
                }
                self.last_associated = Some(face.rank);

                e.base = history.bind(
                    layer,
                    Family::Enhancement,
                    enhancement,
                    e.source,
                    layout,
                    pupil_max,
                )?;
                e.association = A::Associated(face.rank);
            }
            Signal::InvalidFace | Signal::InvalidEnhancement => unreachable!("no instance"),
        }
        Ok(())
    }
}

impl AuSei<'_> {
    pub(super) fn observe_face(
        &mut self,
        nal: &VvcNalUnit,
        messages: &VvcSeiMessages,
        raw: usize,
        kept: usize,
        bytes: &mut Option<Bytes>,
    ) -> VvcCodecResult<()> {
        for (header, offset, signal, layout) in messages.face_video_payloads() {
            self.content.charge(1)?;
            let body = payload(bytes.get_or_insert_with(|| rbsp(nal)), header, offset)?;
            let value = self.content.intern(header.kind, body);
            self.targets.face.events.push(Event {
                source: Source { raw, kept, offset },
                signal,
                layer: nal.header().nuh_layer_id,
                association: Binding::Unknown,
                base: None,
            });
            self.face
                .records
                .push((value, nal.header().temporal_id(), layout.cloned()));
        }
        Ok(())
    }
    pub(in crate::access) fn check_face(
        &mut self,
        starts: u64,
    ) -> Result<(), (usize, VvcCodecError)> {
        let history = &mut self.nesting.face;
        history.begin(starts, self.face.projected);
        // H.266 D.6.2 excludes these suffix messages from scalable
        // nesting. A layer has at most one PU per AU.
        let mut pus = BTreeMap::<u8, Pu>::new();
        let mut charged = context::Budget::default();
        for (index, (event, (value, tid, layout))) in self
            .targets
            .face
            .events
            .iter_mut()
            .zip(self.face.records.drain(..))
            .enumerate()
        {
            pus.entry(event.layer.get())
                .or_default()
                .bind(history, event, index, value, layout)
                .map_err(|e| (event.source.raw, e))?;
            if let Some(base) = event.base
                && let Some(layout) = history.predictor(event.layer.get(), event.signal)
            {
                self.targets
                    .face
                    .contexts
                    .insert(event, tid, layout, base, &mut charged);
            }
        }
        Ok(())
    }
}
