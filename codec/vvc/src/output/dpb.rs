//! Reference marking (§§8.3.2–4), storage and bumping (Annex C.5.2).
use super::{
    VvcOutputBatch, VvcPictureOutput,
    references::{Mark, VvcReferenceBinding, VvcReferenceSource, VvcReferenceTarget},
    refresh::{Kind, Role},
    sequence::Picture,
};
use crate::{VvcCodecError, VvcCodecResult, VvcNaluType, access::VvcReferenceGeometry};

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
    poc: i32,
    tid: u8,
    non_ref: bool,
    marking: Marking,
    // Some(PicLatencyCount) iff marked "needed for output".
    latency: Option<u64>,
    origin: Origin,
    geometry: VvcReferenceGeometry,
    subpictures: Vec<(u16, Origin)>,
}

impl<T: Copy> Entry<T> {
    fn new(picture: &Picture, id: Option<T>, poc: i32, marking: Marking) -> Self {
        Self {
            id,
            poc,
            tid: picture.tid,
            non_ref: id.is_some() && picture.non_ref,
            marking,
            latency: (id.is_some() && picture.output).then_some(0),
            origin: Origin::new(picture.role.kind),
            geometry: picture.geometry,
            subpictures: picture
                .subpictures
                .iter()
                .map(|s| (s.id, Origin::new(s.role.kind)))
                .collect(),
        }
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
        let same_tid = self.tid == picture.tid;
        self.origin
            .check(picture.role, active, same_tid, self.id.is_none())?;
        if let Some(region) = picture.subpictures.get(index) {
            let Some((id, origin)) = self.subpictures.get(index) else {
                return Err(VvcCodecError::picture("missing reference subpicture"));
            };
            // The assembler fixes the SPS throughout the CLVS. This fixes
            // CTU size, region geometry and treatment. The PPS can still
            // change the coded dimensions and the ID assigned to this index.
            if active
                && region.treated_as_picture
                && (self.geometry.coded_size() != picture.geometry.coded_size() || *id != region.id)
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
    last_output: Option<i32>,
}

impl<T> Default for Dpb<T> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            last_output: None,
        }
    }
}

impl<T: Copy> Dpb<T> {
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
            slot.marking != Marking::Unused && target.matches(slot.poc, picture.modulus)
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
            if self.entries.len() + 1 >= picture.limits.capacity {
                return Err(VvcCodecError::picture("unavailable references exceed DPB"));
            }
            let marking = if target.long_term() {
                Marking::Long
            } else {
                Marking::Short
            };
            self.entries
                .push(Entry::new(picture, None, target.generated_poc(), marking));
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
        let scale = picture.geometry.reference_scale(slot.geometry, active)?;
        if collocated && !picture.geometry.collocated_compatible(slot.geometry) {
            return Err(VvcCodecError::picture(
                "incompatible collocated reference geometry",
            ));
        }
        let source = match slot.id {
            Some(id) => VvcReferenceSource::Picture { id, poc: slot.poc },
            None => VvcReferenceSource::Generated { poc: slot.poc },
        };
        Ok(VvcReferenceBinding {
            target,
            source,
            active,
            scale: Some(scale),
        })
    }

    pub fn mark(&mut self, picture: &Picture, selected: &[Mark]) {
        for entry in &mut self.entries {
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
        self.entries
            .retain(|e| e.marking != Marking::Unused || e.latency.is_some());
    }

    /// C.5.2.2: follow the signalled flag even across a DPB size or format
    /// change, as recommended for the optional decoder choice in step 1.
    pub fn start_sequence(
        &mut self,
        discard: bool,
        batch: &mut VvcOutputBatch<T>,
    ) -> VvcCodecResult<()> {
        if discard {
            batch.discarded.extend(
                self.entries
                    .iter()
                    .filter(|entry| entry.latency.is_some())
                    .filter_map(|entry| entry.id),
            );
        } else {
            while self.pending() != 0 {
                batch.before.push(self.bump()?.1);
            }
        }
        self.entries.clear();
        self.last_output = None;
        Ok(())
    }

    pub fn store(
        &mut self,
        picture: &Picture,
        id: T,
        batch: &mut VvcOutputBatch<T>,
    ) -> VvcCodecResult<()> {
        if self.entries.iter().any(|e| e.poc == picture.poc) {
            return Err(VvcCodecError::picture("duplicate DPB picture order count"));
        }
        // C.5.2.2: making room may output multiple still-referenced pictures
        // before an unused buffer is finally freed.
        while self.entries.len() >= picture.limits.capacity {
            batch.before.push(self.bump()?.1);
        }
        if picture.output {
            if self.last_output.is_some_and(|p| p >= picture.poc) {
                return Err(VvcCodecError::picture(
                    "picture precedes a committed output",
                ));
            }
            for entry in &mut self.entries {
                if entry.poc > picture.poc
                    && let Some(age) = &mut entry.latency
                {
                    *age += 1;
                }
            }
        }
        // §C.3.4 stores even ph_non_ref_pic_flag pictures. Their use as a
        // reference is prohibited, and the next marking pass can remove them.
        self.entries
            .push(Entry::new(picture, Some(id), picture.poc, Marking::Short));
        while self.pending() > picture.limits.reorder
            || picture.limits.latency.is_some_and(|limit| {
                self.entries
                    .iter()
                    .any(|e| e.latency.is_some_and(|age| age >= limit))
            })
        {
            self.release(batch)?;
        }
        Ok(())
    }

    pub fn end_bitstream(&mut self, batch: &mut VvcOutputBatch<T>) -> VvcCodecResult<()> {
        while self.pending() != 0 {
            self.release(batch)?;
        }
        self.entries.clear();
        Ok(())
    }

    fn pending(&self) -> usize {
        self.entries
            .iter()
            .filter(|slot| slot.latency.is_some())
            .count()
    }

    fn release(&mut self, batch: &mut VvcOutputBatch<T>) -> VvcCodecResult<()> {
        let (poc, id) = self.bump()?;
        if poc == batch.poc {
            batch.output = VvcPictureOutput::Immediate;
        } else if batch.output == VvcPictureOutput::Immediate {
            batch.after.push(id);
        } else {
            batch.before.push(id);
        }
        Ok(())
    }

    // C.5.2.4. Never substitute the most recently decoded picture when no
    // candidate exists. A full set of retained references is an error.
    fn bump(&mut self) -> VvcCodecResult<(i32, T)> {
        let (index, entry) = self
            .entries
            .iter_mut()
            .enumerate()
            .filter(|(_, e)| e.latency.is_some())
            .min_by_key(|(_, e)| e.poc)
            .ok_or_else(|| VvcCodecError::picture("no output picture can free DPB capacity"))?;
        let id = entry
            .id
            .ok_or_else(|| VvcCodecError::picture("unavailable output picture"))?;
        let poc = entry.poc;
        if self.last_output.is_some_and(|last| last >= poc) {
            return Err(VvcCodecError::picture("non-increasing DPB output"));
        }
        self.last_output = Some(poc);
        entry.latency = None;
        if entry.marking == Marking::Unused {
            self.entries.remove(index);
        }
        Ok((poc, id))
    }
}
