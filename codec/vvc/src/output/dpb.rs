//! Reference marking (§§8.3.2–4), storage and bumping (Annex C.5.2).
use super::{
    OutputError, OutputResult, VvcAlphaSampleEvent, VvcOrderSignal, VvcOutputBatch,
    VvcPendingOutput, VvcPictureOutput, alpha, drap,
    fields::{Histories, Queued},
    packed,
    references::{Mark, VvcReferenceBinding, VvcReferenceSource, VvcReferenceTarget},
    refresh::{Kind, Region, Role},
    regions,
    sequence::Picture,
};
use crate::{
    VvcCodecError, VvcCodecResult, VvcLayerId, VvcNaluType,
    access::{OutputTime, VvcDirectReference, VvcReferenceGeometry},
};

// §8.3.2 limits the POC distance to a long-term reference.
const LONG_TERM_DISTANCE: u32 = 1 << 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Marking {
    Unused,
    Short,
    Long,
}

/// The relevant order relationships for one DPB entry, maintained for the
/// full picture and independently for each collocated subpicture (§8.3.2).
#[derive(Debug, Clone, Copy)]
struct Origin {
    kind: Kind,
    before_stsa: bool,
    before_irap: bool,
}

impl Origin {
    fn new(kind: Kind) -> Self {
        Self {
            kind,
            before_stsa: false,
            before_irap: false,
        }
    }

    fn mark(&mut self, current: Kind, same_tid: bool) {
        self.before_irap |= current.refresh().is_some_and(VvcNaluType::is_irap);
        self.before_stsa |= same_tid && current == Kind::Uniform(VvcNaluType::StsaNut);
    }

    fn check(
        &self,
        current: Role,
        active: bool,
        same_tid: bool,
        generated: bool,
    ) -> VvcCodecResult<()> {
        use VvcNaluType::*;
        if generated && !current.recovery.allows_generated(active) {
            return Err(VvcCodecError::picture(
                "unavailable reference outside recovery",
            ));
        }
        if active && same_tid && (self.before_stsa || current.kind == Kind::Uniform(StsaNut)) {
            return Err(VvcCodecError::picture("invalid temporal reference"));
        }
        // A mixed RASL picture can contain a usable RADL subpicture. Check
        // its collocated region below instead of rejecting the whole picture.
        if active
            && current.kind == Kind::Uniform(RadlNut)
            && (self.kind == Kind::Uniform(RaslNut) || self.before_irap)
        {
            return Err(VvcCodecError::picture("RADL depends on a skipped picture"));
        }
        let prior = self.before_irap || self.kind.leading();
        if prior && !current.kind.leading() && (active || !current.first_field) {
            return Err(VvcCodecError::picture(
                "reference precedes the associated IRAP",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct Entry<T> {
    // Only §8.3.4 can create an entry without a coded picture identity.
    id: Option<T>,
    layer: VvcLayerId,
    ilrp_refresh: bool,
    poc: i32,
    tid: u8,
    non_ref: bool,
    marking: Marking,
    // Some(PicLatencyCount) iff marked "needed for output".
    latency: Option<u64>,
    signals: Option<Queued>,
    time: Option<OutputTime>,
    group: Option<packed::Group<T>>,
    alpha: alpha::Queued,
    regions: regions::Queued,
    // No state for generated pictures or output left from an older CLVS.
    rap: Option<drap::Slot>,
    origin: Origin,
    geometry: VvcReferenceGeometry,
    subpictures: Vec<(Region, Origin)>,
}

impl<T: Copy> Entry<T> {
    fn new(picture: &Picture, id: Option<T>, poc: i32, marking: Marking) -> Self {
        Self {
            id,
            layer: picture.layer,
            ilrp_refresh: picture.gdr_recovery_zero
                || picture
                    .role
                    .kind
                    .refresh()
                    .is_some_and(VvcNaluType::is_irap),
            poc,
            tid: picture.tid,
            non_ref: id.is_some() && picture.non_ref,
            marking,
            latency: (id.is_some() && picture.output).then_some(0),
            signals: None,
            time: None,
            group: None,
            alpha: alpha::Queued::default(),
            regions: regions::Queued::default(),
            rap: None,
            origin: Origin::new(picture.role.kind),
            geometry: picture.geometry,
            subpictures: picture
                .subpictures
                .iter()
                .map(|s| (s.region, Origin::new(s.role.kind)))
                .collect(),
        }
    }

    fn bind(
        &self,
        picture: &Picture,
        target: VvcReferenceTarget,
        active: bool,
        collocated: bool,
    ) -> VvcCodecResult<VvcReferenceBinding<T>> {
        let scale = picture.geometry.reference_scale(self.geometry, active)?;
        if collocated && !picture.geometry.collocated_compatible(self.geometry) {
            return Err(VvcCodecError::picture(
                "incompatible collocated reference geometry",
            ));
        }
        // D.10.2 constrains only ColPic. A same-layer coded picture
        // retained across the associated CRA precedes it in decoding
        // order. An ILRP belongs to this AU and an unavailable picture
        // has no coded origin. Neither can establish that relation.
        if collocated
            && picture.constrained_rasl
            && self.layer == picture.layer
            && self.id.is_some()
            && self.origin.before_irap
        {
            return Err(VvcCodecError::picture(
                "constrained RASL collocated reference precedes the associated CRA",
            ));
        }
        let source = match self.id {
            Some(id) => VvcReferenceSource::Picture { id, poc: self.poc },
            None => VvcReferenceSource::Generated { poc: self.poc },
        };
        Ok(VvcReferenceBinding {
            target,
            source,
            active,
            scale: Some(scale),
        })
    }

    fn check(
        &self,
        picture: &Picture,
        index: usize,
        active: bool,
        long_term: bool,
    ) -> VvcCodecResult<()> {
        if self.non_ref || self.poc == picture.poc {
            return Err(VvcCodecError::picture("invalid reference picture"));
        }
        if long_term && self.poc.abs_diff(picture.poc) >= LONG_TERM_DISTANCE {
            return Err(VvcCodecError::picture(
                "long-term POC distance out of range",
            ));
        }
        if active && self.tid > picture.tid {
            return Err(VvcCodecError::picture("invalid temporal reference"));
        }
        if active && picture.output && self.rap.is_some_and(|slot| !slot.permits(picture.poc)) {
            return Err(VvcCodecError::picture(
                "active reference crosses a dependent RAP",
            ));
        }
        let same_tid = self.tid == picture.tid;
        self.origin
            .check(picture.role, active, same_tid, self.id.is_none())?;
        if let Some(region) = picture.subpictures.get(index) {
            let Some((shape, origin)) = self.subpictures.get(index) else {
                return Err(VvcCodecError::picture("missing reference subpicture"));
            };
            // The assembler fixes the SPS throughout the CLVS. This fixes
            // CTU size, region geometry and treatment. The PPS can still
            // change the coded dimensions and the ID assigned to this index.
            if active
                && region.region.treated_as_picture
                && (self.geometry.coded_size() != picture.geometry.coded_size()
                    || shape.id != region.region.id)
            {
                return Err(VvcCodecError::picture("mismatched reference subpicture"));
            }
            origin.check(region.role, active, same_tid, self.id.is_none())?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub(super) struct Dpb<T> {
    entries: Vec<Entry<T>>,
    last_output: Option<(i32, u8)>,
    last_time: Option<OutputTime>,
    pending_interval: Option<(crate::VvcAssemblyPosition, T, usize, &'static str)>,
    histories: Histories<T>,
    pub(super) packed_group: Option<packed::Group<T>>,
    alpha: alpha::Samples<T>,
    regions: regions::Histories<T>,
}

impl<T> Default for Dpb<T> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            last_output: None,
            last_time: None,
            pending_interval: None,
            histories: Histories::default(),
            packed_group: None,
            alpha: alpha::Samples::default(),
            regions: regions::Histories::default(),
        }
    }
}

impl<T> Dpb<T> {
    pub fn into_pending_output(mut self) -> VvcPendingOutput<T> {
        // Keep the existing output ordering and watermark for bump().
        // Retire all reference-only slots and per-subpicture histories.
        self.entries.retain_mut(|e| {
            e.marking = Marking::Unused;
            e.rap = None;
            e.subpictures = Vec::new();
            e.latency.is_some()
        });
        VvcPendingOutput(self)
    }
}

impl<T: Copy> Dpb<T> {
    // §C.1. The selected temporal ceiling must actually occur. A hidden
    // picture can supply that evidence, even after the first releases.
    pub(super) fn confirm_timing(&mut self, now: Option<&OutputTime>) -> OutputResult<T, ()> {
        if let Some((origin, id, nal, reason)) = &self.pending_interval {
            if let Some(now) = now.filter(|now| origin.same_as(&now.origin)) {
                if now.witnessed {
                    return Err(OutputError::Signal {
                        id: *id,
                        signal: VvcOrderSignal::PictureTiming(*nal),
                        reason,
                    });
                }
            } else {
                self.pending_interval = None;
            }
        }
        // Old, unwitnessed clocks cannot acquire a witness after a break.
        // Retire their evidence before a later bump drains multiple epochs.
        for stamp in self
            .entries
            .iter_mut()
            .map(|e| &mut e.time)
            .chain([&mut self.last_time])
        {
            if let Some(time) = stamp
                && !time.witnessed
            {
                if let Some(current) = now.filter(|n| time.origin.same_as(&n.origin)) {
                    time.witnessed = current.witnessed;
                } else {
                    *stamp = None;
                }
            }
        }
        Ok(())
    }

    /// Pending output still names a PU even after it is unused for reference.
    pub fn contains_id(&self, id: T) -> bool
    where
        T: Eq,
    {
        self.entries.iter().any(|e| e.id == Some(id))
    }

    pub fn retained_references(&self) -> impl Iterator<Item = (T, bool)> + '_ {
        self.entries.iter().filter_map(|entry| {
            (entry.marking != Marking::Unused && !entry.non_ref)
                .then_some((entry.id?, entry.marking == Marking::Long))
        })
    }

    pub fn resolve(
        &mut self,
        picture: &Picture,
        index: usize,
        target: VvcReferenceTarget,
        active: bool,
        collocated: bool,
    ) -> VvcCodecResult<VvcReferenceBinding<T>> {
        let mut matches = self.entries.iter().filter(|slot| {
            slot.layer == picture.layer
                && slot.marking != Marking::Unused
                && target.matches(slot.poc, picture.modulus)
        });
        let first = matches.next();
        if matches.next().is_some() {
            return Err(VvcCodecError::picture("ambiguous long-term POC LSB in DPB"));
        }
        let slot = if let Some(slot) = first {
            slot
        } else if picture.clvss {
            // §8.3.4.1. IDR without RPL syntax has no entries to resolve.
            // Generated pictures consume capacity but can never be displayed.
            // A partial CLVSS may still have prior pictures awaiting
            // output. Only references must fit alongside this PU now.
            // C.5.2.2 frees any pending unused pictures before storage.
            if self
                .entries
                .iter()
                .filter(|e| e.marking != Marking::Unused)
                .count()
                + 1
                >= picture.limits.capacity
            {
                return Err(VvcCodecError::picture("unavailable references exceed DPB"));
            }
            let marking = if target.long_term() {
                Marking::Long
            } else {
                Marking::Short
            };
            self.entries
                .push(Entry::new(picture, None, target.generated_poc()?, marking));
            self.entries.last().expect("just inserted")
        } else if active {
            return Err(VvcCodecError::picture("missing active reference picture"));
        } else {
            return Ok(VvcReferenceBinding {
                target,
                active,
                source: VvcReferenceSource::Missing,
                scale: None,
            });
        };
        slot.check(picture, index, active, target.long_term())?;
        slot.bind(picture, target, active, collocated)
    }

    /// §8.3.2. The caller resolves the VPS index against the lower layers
    /// already observed in this AU. A missing ILRP can never be synthesized.
    pub fn resolve_inter_layer(
        &self,
        picture: &Picture,
        index: usize,
        layer: VvcDirectReference,
        active: bool,
        collocated: bool,
    ) -> VvcCodecResult<(VvcReferenceBinding<T>, bool)> {
        if !active || layer.layer_id.get() >= picture.layer.get() {
            return Err(VvcCodecError::picture(
                "invalid inter-layer reference entry",
            ));
        }
        let slot = self
            .entries
            .iter()
            .find(|e| {
                e.layer == layer.layer_id
                    && e.poc == picture.poc
                    && e.marking != Marking::Unused
                    && e.id.is_some()
            })
            .ok_or_else(|| VvcCodecError::picture("missing inter-layer reference picture"))?;
        if slot.non_ref
            || slot.tid > picture.tid
            || (!slot.ilrp_refresh && slot.tid >= layer.max_tid_plus1)
        {
            return Err(VvcCodecError::picture(
                "ineligible inter-layer reference picture",
            ));
        }
        let whole = slot.subpictures.is_empty();
        let current = picture.subpictures.get(index);
        // A treated region of the reference layer imposes the reciprocal
        // layout constraint on every layer using it, including every ID.
        if !whole
            && (slot.subpictures.iter().any(|(s, _)| s.treated_as_picture)
                || current.is_some_and(|s| s.region.treated_as_picture))
            && (picture.geometry.coded_size() != slot.geometry.coded_size()
                || !slot
                    .subpictures
                    .iter()
                    .map(|(region, _)| *region)
                    .eq(picture.subpictures.iter().map(|sub| sub.region)))
        {
            return Err(VvcCodecError::picture("mismatched inter-layer subpictures"));
        }
        let radl = Kind::Uniform(VvcNaluType::RadlNut);
        let rasl = Kind::Uniform(VvcNaluType::RaslNut);
        let radl_region = current.map_or(picture.role.kind, |s| s.role.kind) == radl;
        if (picture.role.kind == radl && slot.origin.kind == rasl)
            || (radl_region
                && (slot
                    .subpictures
                    .get(index)
                    .is_some_and(|(_, o)| o.kind == rasl)
                    || (whole && slot.origin.kind == rasl)))
        {
            return Err(VvcCodecError::picture(
                "RADL refers to a RASL in another layer",
            ));
        }
        let target = VvcReferenceTarget::InterLayer {
            layer_id: layer.layer_id,
            poc: picture.poc,
        };
        Ok((slot.bind(picture, target, true, collocated)?, whole))
    }

    /// Apply every affected layer boundary to the old AU population
    /// together. A lower-numbered layer in the new AU can be output
    /// before a higher-numbered primary's PU has been visited.
    pub fn end_alpha_layers(&mut self, ends: u64, output: &mut Vec<VvcAlphaSampleEvent<T>>) {
        self.alpha.close(ends, output);
        for entry in &mut self.entries {
            if entry.latency.is_some() {
                entry.alpha.close(entry.layer, ends);
            }
        }
    }

    /// A CLVSS alone does not begin a new CVS. Keep pending output and
    /// every other layer's reference state (§8.3.3).
    pub fn start_layer(&mut self, layer: VvcLayerId) -> OutputResult<T, ()> {
        self.histories.end_layer(layer)?;
        for entry in &mut self.entries {
            if entry.layer == layer {
                entry.marking = Marking::Unused;
                entry.rap = None;
            }
        }
        self.remove_unused();
        Ok(())
    }

    fn remove_unused(&mut self) {
        self.entries
            .retain(|e| e.marking != Marking::Unused || e.latency.is_some());
    }

    pub fn mark(&mut self, picture: &Picture, selected: &[Mark]) {
        // An ILRP is marked long-term by §8.3.3 and restored to short-term
        // by §8.1.2 before the next PU. That transient mark never changes
        // the committed state of another layer.
        for entry in &mut self.entries {
            // A prior CLVS can have an unused picture awaiting output at
            // the POC of a generated LTRP. Never revive the former ID.
            if entry.layer != picture.layer || entry.marking == Marking::Unused {
                continue;
            }
            let retained = selected.binary_search_by_key(&entry.poc, |r| r.poc);
            match retained {
                Err(_) => entry.marking = Marking::Unused,
                Ok(i) if selected[i].long_term => entry.marking = Marking::Long,
                Ok(_) => {}
            }
            if !picture.clvss {
                let same_tid = entry.tid == picture.tid;
                entry.origin.mark(picture.role.kind, same_tid);
                for ((_, origin), region) in entry.subpictures.iter_mut().zip(&picture.subpictures)
                {
                    origin.mark(region.role.kind, same_tid);
                }
            }
        }
        self.remove_unused();
    }

    /// C.5.2.2: follow the signalled flag even across a DPB size or format
    /// change, as recommended for the optional decoder choice in step 1.
    pub fn start_sequence(
        &mut self,
        discard: bool,
        batch: &mut VvcOutputBatch<T>,
    ) -> OutputResult<T, ()> {
        if discard {
            batch.discarded.extend(
                self.entries
                    .iter()
                    .filter(|entry| entry.latency.is_some())
                    .filter_map(|entry| entry.id),
            );
        } else {
            while self.pending() != 0 {
                self.bump(batch, |batch, _, id| batch.before.push(id))?;
            }
        }
        self.histories.finish(discard)?;
        self.alpha.close(u64::MAX, &mut batch.alpha_samples);
        self.regions.clear();
        self.entries.clear();
        self.last_output = None;
        Ok(())
    }

    pub fn store(
        &mut self,
        picture: &Picture,
        id: T,
        batch: &mut VvcOutputBatch<T>,
        following: drap::Following,
        signals: crate::access::OutputSignals<'_>,
    ) -> OutputResult<T, ()> {
        if self
            .entries
            .iter()
            .any(|e| e.layer == picture.layer && e.poc == picture.poc)
        {
            return Err(VvcCodecError::picture("duplicate DPB picture order count").into());
        }
        // C.5.2.2: making room may output multiple still-referenced pictures
        // before an unused buffer is finally freed.
        while self.entries.len() >= picture.limits.capacity {
            self.bump(batch, |batch, _, id| batch.before.push(id))?;
        }
        let mut current = drap::Slot::new(&following);
        if picture.output {
            // §C.3.3 (1610) only applies with PictureOutputFlag set.
            // Hidden pictures still advance the removal clock.
            if let Some(time) = signals.hrd
                && let Some(reason) = time.stamp.output_issue()
            {
                return Err(OutputError::Signal {
                    id,
                    signal: VvcOrderSignal::PictureTiming(time.nal),
                    reason,
                });
            }
            if self
                .last_output
                .is_some_and(|p| p >= (picture.poc, picture.layer.get()))
            {
                return Err(VvcCodecError::picture("picture precedes a committed output").into());
            }
            for entry in &mut self.entries {
                if entry.layer == picture.layer
                    && let Some(previous) = &mut entry.rap
                {
                    previous.observe(
                        entry.poc,
                        entry.latency.is_some(),
                        &mut current,
                        picture.poc,
                        &following,
                    )?;
                }
                if entry.poc > picture.poc
                    && let Some(age) = &mut entry.latency
                {
                    *age += 1;
                }
            }
        }
        // §C.3.4 stores even ph_non_ref_pic_flag pictures. Their use as a
        // reference is prohibited, and the next marking pass can remove them.
        let mut entry = Entry::new(picture, Some(id), picture.poc, Marking::Short);
        entry.rap = Some(current);
        if entry.latency.is_some() {
            entry.time = signals.hrd.cloned();
            entry.group = self.packed_group.clone();
            entry.signals = Some(self.histories.queue(
                picture.layer,
                picture.field,
                signals,
                id,
                picture.poc,
            )?);
            entry.alpha = alpha::Queued::capture(signals);
            // A later decoded declaration can precede this picture at output.
            entry.regions = regions::Queued::capture(signals);
        } else if signals.neural.is_some() {
            self.histories
                .hidden_neural(picture.layer, signals, id, picture.poc)?;
        }
        if let Some(queued) = entry.signals.as_ref() {
            self.histories.preview_vui_colour(
                (entry.poc, id, queued),
                self.entries
                    .iter()
                    .filter_map(|e| Some((e.poc, e.id?, e.signals.as_ref()?))),
                &mut batch.vui_colour_changes,
            );
        }
        self.entries.push(entry);
        while self.pending() > picture.limits.reorder
            || picture.limits.latency.is_some_and(|limit| {
                self.entries
                    .iter()
                    .any(|e| e.latency.is_some_and(|age| age >= limit))
            })
        {
            self.release(picture.layer, batch)?;
        }
        Ok(())
    }

    pub fn end_bitstream(
        &mut self,
        layer: VvcLayerId,
        batch: &mut VvcOutputBatch<T>,
    ) -> OutputResult<T, ()> {
        while self.pending() != 0 {
            self.release(layer, batch)?;
        }
        self.histories.finish(false)?;
        self.alpha.finish(&mut batch.alpha_samples);
        self.regions.clear();
        self.entries.clear();
        Ok(())
    }

    fn pending(&self) -> usize {
        self.entries
            .iter()
            .filter(|slot| slot.latency.is_some())
            .count()
    }

    fn release(&mut self, layer: VvcLayerId, batch: &mut VvcOutputBatch<T>) -> OutputResult<T, ()> {
        self.bump(batch, |batch, key, id| {
            if key == (batch.poc, layer.get()) {
                batch.output = VvcPictureOutput::Immediate;
            } else if batch.output == VvcPictureOutput::Immediate {
                batch.after.push(id);
            } else {
                batch.before.push(id);
            }
        })
    }

    // C.5.2.4. One bump releases *all* pending pictures with the minimum
    // POC, in layer order, even if the first alone would satisfy a limit.
    fn bump(
        &mut self,
        batch: &mut VvcOutputBatch<T>,
        mut output: impl FnMut(&mut VvcOutputBatch<T>, (i32, u8), T),
    ) -> OutputResult<T, ()> {
        let poc = self
            .entries
            .iter()
            .filter(|e| e.latency.is_some())
            .map(|e| e.poc)
            .min()
            .ok_or_else(|| VvcCodecError::picture("no output picture can free DPB capacity"))?;
        while let Some(entry) = self
            .entries
            .iter_mut()
            .filter(|e| e.latency.is_some() && e.poc == poc)
            .min_by_key(|e| e.layer.get())
        {
            let key = (poc, entry.layer.get());
            if self.last_output.is_some_and(|last| last >= key) {
                return Err(VvcCodecError::picture("non-increasing DPB output").into());
            }
            let id = entry
                .id
                .ok_or_else(|| VvcCodecError::picture("unavailable output picture"))?;
            if let (Some(last), Some(now)) = (&self.last_time, &entry.time)
                && let Some(reason) = now.issue_after(last)
            {
                if now.witnessed || last.witnessed {
                    return Err(OutputError::Signal {
                        id,
                        signal: VvcOrderSignal::PictureTiming(now.nal),
                        reason,
                    });
                }
                self.pending_interval
                    .get_or_insert_with(|| (now.origin.clone(), id, now.nal, reason));
            }
            self.last_time = entry.time.take();
            let signals = entry.signals.take().expect("queued output picture");
            self.histories
                .release(id, poc, signals, entry.group.take().as_ref(), batch)?;
            self.regions.release(
                entry.layer,
                id,
                std::mem::take(&mut entry.regions),
                &mut batch.annotated_regions,
            )?;
            self.alpha
                .release(entry.layer, id, entry.alpha, &mut batch.alpha_samples);
            self.last_output = Some(key);
            entry.latency = None;
            output(batch, key, id);
        }
        self.remove_unused();
        Ok(())
    }
}
