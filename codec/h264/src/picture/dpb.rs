//! H.264 §§8.2.4–8.2.5. Retain reference metadata only. A list
//! describes available prediction pictures for a slice. Block-level choices
//! would require decoding the slice data.

use crate::{
    errors::H264CodecResult,
    slice::{Mmco, RefMarking, RefModification, SliceHeader, SliceType},
    sps::Sps,
};

use super::{
    Parity, ReferenceClass, ReferenceTarget, RetainedReference, SliceReferences, invalid,
    max_frame_num,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    Short(u16), // FrameNum, wrapped relative to each new picture
    Long(u64),  // LongTermFrameIdx
}

/// Both fields use one storage identity, even when an operation targets
/// just the previously marked sibling.
#[derive(Debug, Clone, Copy)]
struct CurrentField {
    id: u32,
    parity: Parity,
}

impl CurrentField {
    fn relative(self, same: bool) -> Parity {
        if same {
            self.parity
        } else {
            self.parity.other()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    Coded { id: u32, fields: [i64; 2] },
    // §8.2.5.2. A gap has no captured identity and POC type 0 has no
    // inferred order counts. B lists exclude such entries.
    Inferred(Option<[i64; 2]>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Reference {
    slot: Slot,
    origin: Origin,
    // None denotes a full frame or complementary reference field pair.
    only_field: Option<Parity>,
}

impl Reference {
    fn id(&self) -> Option<u32> {
        match self.origin {
            Origin::Coded { id, .. } => Some(id),
            Origin::Inferred(_) => None,
        }
    }

    fn target(&self, field: Option<Parity>) -> Option<ReferenceTarget> {
        Some(ReferenceTarget {
            id: self.id()?,
            field,
            class: match self.slot {
                Slot::Short(_) => ReferenceClass::ShortTerm,
                Slot::Long(_) => ReferenceClass::LongTerm,
            },
        })
    }

    fn poc(&self) -> Option<i64> {
        let fields = match self.origin {
            Origin::Coded { fields, .. } => fields,
            Origin::Inferred(fields) => fields?,
        };
        Some(match self.only_field {
            Some(parity) => fields[parity as usize],
            None => fields[0].min(fields[1]),
        })
    }

    fn available(&self, target: Option<Parity>) -> bool {
        self.only_field.is_none() || self.only_field == target
    }
}

#[derive(Default, Debug, Clone)]
pub(super) struct Dpb {
    refs: Vec<Reference>,
    // MaxLongTermFrameIdx + 1. Zero means no long-term indices.
    long_limit: u64,
}

// For frames, PicNum is FrameNumWrap. LongTermPicNum is the unmodified index.
fn pic_num(frame_num: u16, current: u16, max: u32) -> i64 {
    if frame_num > current {
        i64::from(frame_num) - i64::from(max)
    } else {
        i64::from(frame_num)
    }
}

// Each ordered list has a short-term prefix and a long-term suffix.
// Field parity changes only the subsequent expansion and list editing.
struct Initial<T> {
    lists: [Vec<T>; 2],
    short_count: usize,
    swap: bool,
}

fn edit_list<T: Copy + Eq>(
    list: &mut [Option<T>],
    edits: &[RefModification],
    mut pred: u64,
    max: u64,
    mut resolve: impl FnMut(bool, u64) -> H264CodecResult<Option<T>>,
) -> H264CodecResult<()> {
    use RefModification::{Add, LongTerm, Subtract};
    for (i, &edit) in edits.iter().enumerate() {
        let target = match edit {
            LongTerm(index) => resolve(true, index)?,
            Add(diff) | Subtract(diff) => {
                if !(1..=max).contains(&diff) {
                    return Err(invalid("invalid H.264 picture number difference"));
                }
                pred = if matches!(edit, Add(_)) {
                    (pred + diff) % max
                } else {
                    (pred + max - diff) % max
                };
                resolve(false, pred)?
            }
        };
        // Preserve the selected prefix even when an edit repeats its ID.
        let tail = &mut list[i..];
        let end = target
            .and_then(|id| tail.iter().position(|&v| v == Some(id)))
            .unwrap_or(tail.len() - 1);
        tail[..=end].rotate_right(1);
        tail[0] = target;
    }
    Ok(())
}

fn list_count(h: &SliceHeader) -> usize {
    match h.slice_type {
        SliceType::I | SliceType::SI => 0,
        SliceType::B => 2,
        _ => 1,
    }
}

fn active(h: &SliceHeader, list: usize, max: usize) -> H264CodecResult<usize> {
    let count = usize::from(h.active_refs[list]);
    if !(1..=max).contains(&count) || h.modifications[list].len() > count {
        return Err(invalid("invalid H.264 reference list length"));
    }
    Ok(count)
}

impl Dpb {
    pub(super) fn entries(&self) -> impl Iterator<Item = RetainedReference> + '_ {
        self.refs.iter().filter_map(|entry| {
            Some(RetainedReference {
                id: entry.id()?,
                slot: entry.slot,
                only_field: entry.only_field,
            })
        })
    }

    #[cfg(feature = "decode")]
    pub(super) fn len(&self) -> usize {
        self.refs.len()
    }

    /// §7.4.3 (7-26) checks every missing number and the current number
    /// against the original short-term set, before sliding or adaptive marking.
    pub(super) fn check_frame_numbers(
        &self,
        first: u32,
        missing: u32,
        modulus: u32,
    ) -> H264CodecResult<()> {
        if self.refs.iter().any(|r| {
            matches!(r.slot, Slot::Short(n) if
            (u32::from(n) + modulus - first) % modulus <= missing)
        }) {
            return Err(invalid("AVC frame_num overlaps a short-term reference"));
        }
        Ok(())
    }

    pub(super) fn infer(
        &mut self,
        frame_num: u16,
        sps: &Sps,
        fields: Option<[i64; 2]>,
    ) -> H264CodecResult<()> {
        self.slide(frame_num, sps)?;
        self.refs.push(Reference {
            slot: Slot::Short(frame_num),
            origin: Origin::Inferred(fields),
            only_field: None,
        });
        Ok(())
    }

    fn initial<'a, T: Copy>(
        &'a self,
        header: &SliceHeader,
        sps: &Sps,
        poc: i64,
        project: impl Fn(&'a Reference) -> T,
    ) -> H264CodecResult<Initial<T>> {
        let mut lists = [Vec::new(), Vec::new()];
        let bi = match header.slice_type {
            SliceType::I | SliceType::SI => {
                return Ok(Initial {
                    lists,
                    short_count: 0,
                    swap: false,
                });
            }
            SliceType::P | SliceType::SP => false,
            SliceType::B => true,
        };
        // §8.2.4.2. A non-paired field never predicts a frame, even in MBAFF.
        let fields = header.field_pic_flag == Some(true);
        let eligible = self.refs.iter().filter(|r| fields || r.available(None));
        if eligible.clone().all(|entry| entry.id().is_none()) {
            return Err(invalid("no existing H.264 inter prediction reference"));
        }
        let max = max_frame_num(sps)?;
        let mut short = Vec::new();
        let mut long = Vec::new();
        for entry in eligible {
            match entry.slot {
                Slot::Short(n) => {
                    let key = if bi {
                        let Some(poc) = entry.poc() else { continue };
                        poc
                    } else {
                        pic_num(n, header.frame_num, max)
                    };
                    short.push((key, project(entry)));
                }
                Slot::Long(idx) => long.push((idx, project(entry))),
            }
        }
        short.sort_unstable_by_key(|&(key, _)| key);
        long.sort_unstable_by_key(|&(idx, _)| idx);
        // P/SP use descending PicNum. For B, split at the current POC,
        // then concatenate past (descending) and future (ascending) in the
        // order appropriate to each list. Long-term references always follow.
        let split = if bi {
            if short.windows(2).any(|w| w[0].0 == w[1].0)
                || !fields && short.iter().any(|&(p, _)| p == poc)
            {
                return Err(invalid("ambiguous H.264 reference picture order count"));
            }
            short.partition_point(|&(p, _)| p <= poc)
        } else {
            short.len()
        };
        let past = short[..split].iter().rev().map(|&(_, id)| id);
        let future = short[split..].iter().map(|&(_, id)| id);
        let tail = long.iter().map(|&(_, id)| id);
        lists[0].extend(past.clone().chain(future.clone()).chain(tail.clone()));
        if bi {
            lists[1].extend(future.chain(past).chain(tail));
        }

        Ok(Initial {
            lists,
            short_count: short.len(),
            swap: bi && (split == 0 || split == short.len()),
        })
    }

    fn lookup(&self, slot: Slot, field: Option<Parity>) -> H264CodecResult<Option<&Reference>> {
        match self
            .refs
            .iter()
            .find(|r| r.slot == slot && r.available(field))
        {
            Some(Reference {
                origin: Origin::Inferred(_),
                ..
            }) => Err(invalid(
                "H.264 list modification selects a non-existing frame",
            )),
            entry => Ok(entry),
        }
    }

    pub(super) fn lists(
        &self,
        header: &SliceHeader,
        sps: &Sps,
        poc: i64,
    ) -> H264CodecResult<[Vec<Option<ReferenceTarget>>; 2]> {
        let Initial {
            mut lists, swap, ..
        } = self.initial(header, sps, poc, |r| r.target(None))?;
        if swap && lists[1].len() > 1 {
            lists[1].swap(0, 1)
        }
        let max = u64::from(max_frame_num(sps)?);
        for (i, list) in lists.iter_mut().enumerate().take(list_count(header)) {
            let count = active(header, i, 16)?;
            list.resize(count, None);
            edit_list(
                list,
                &header.modifications[i],
                u64::from(header.frame_num),
                max,
                |long, n| {
                    self.lookup(
                        if long {
                            Slot::Long(n)
                        } else {
                            Slot::Short(n as u16)
                        },
                        None,
                    )
                    .map(|r| r.and_then(|r| r.target(None)))
                },
            )?;
        }
        Ok(lists)
    }

    /// §8.2.4.2.5. Alternate fields of matching and opposite parity
    /// independently within each reference class. The current frame
    /// can contribute its previously decoded field only.
    pub(super) fn field_lists(
        &self,
        h: &SliceHeader,
        sps: &Sps,
        poc: i64,
        current: Parity,
    ) -> H264CodecResult<SliceReferences> {
        let initial = self.initial(h, sps, poc, |r| r)?;
        let mut lists: [Vec<_>; 2] = Default::default();
        let max = u64::from(max_frame_num(sps)?) * 2;
        let mut expanded = initial.lists.map(|frames| {
            let mut list = Vec::with_capacity(frames.len() * 2);
            if frames.is_empty() {
                return list;
            }
            let (short, long) = frames.split_at(initial.short_count);
            for part in [short, long] {
                let matching = |parity| {
                    part.iter()
                        .copied()
                        .filter(move |r| r.available(Some(parity)))
                        .map(move |r| Some((r, parity)))
                };
                let mut other = matching(current.other());
                for entry in matching(current) {
                    list.push(entry);
                    list.extend(other.next());
                }
                list.extend(other);
            }
            list
        });
        // §8.2.4.2.4 compares the full lists after parity expansion,
        // before trimming or applying either list's modifications.
        if expanded[1].len() > 1 && expanded[0] == expanded[1] {
            expanded[1].swap(0, 1);
        }
        for (i, mut list) in expanded.into_iter().enumerate().take(list_count(h)) {
            let count = active(h, i, 32)?;
            list.resize(count, None);
            edit_list(
                &mut list,
                &h.modifications[i],
                2 * u64::from(h.frame_num) + 1,
                max,
                |long, n| {
                    let slot = if long {
                        Slot::Long(n / 2)
                    } else {
                        Slot::Short((n / 2) as u16)
                    };
                    let parity = if n & 1 == 1 { current } else { current.other() };
                    Ok(self.lookup(slot, Some(parity))?.map(|r| (r, parity)))
                },
            )?;
            lists[i] = list
                .into_iter()
                .map(|entry| entry.and_then(|(r, parity)| r.target(Some(parity))))
                .collect();
        }
        Ok(SliceReferences {
            colour_plane_id: h.colour_plane_id,
            slice_type: h.slice_type,
            lists,
            field: Some(current),
        })
    }

    /// Mark the second field after constructing every one of its lists.
    /// Sliding never evicts another picture to complete the current pair.
    pub(super) fn finish_pair(
        &mut self,
        header: &SliceHeader,
        sps: &Sps,
        fields: [i64; 2],
        id: u32,
    ) -> H264CodecResult<()> {
        let parity = Parity::of(header)?;
        let first_slot = self
            .refs
            .iter()
            .find(|r| r.id() == Some(id) && r.only_field == Some(parity.other()))
            .ok_or_else(|| invalid("missing first H.264 field reference"))?
            .slot;
        let slot = match &header.marking {
            RefMarking::Sliding => Slot::Short(header.frame_num),
            RefMarking::Adaptive(ops) => self.adaptive(
                ops,
                header.frame_num,
                sps,
                Some(CurrentField { parity, id }),
            )?,
            _ => return Err(invalid("invalid second H.264 field marking")),
        };
        // §7.4.3.3. Even an intervening MMCO 2 cannot cancel the
        // obligation to repeat the first field's long-term assignment.
        if matches!(first_slot, Slot::Long(_)) && slot != first_slot {
            return Err(invalid("missing matching H.264 second-field MMCO 6"));
        }
        let origin = Origin::Coded { id, fields };
        if let Some(first) = self.refs.iter_mut().find(|r| r.id() == Some(id)) {
            if first.slot != slot {
                return Err(invalid("inconsistent H.264 complementary field marking"));
            }
            first.origin = origin;
            first.only_field = None;
        } else {
            // The first field may already have been released by MMCO 1 or 2.
            self.refs.push(Reference {
                slot,
                origin,
                only_field: Some(parity),
            });
        }
        Ok(())
    }

    pub(super) fn mark(
        &mut self,
        header: &SliceHeader,
        sps: &Sps,
        fields: [i64; 2],
        id: u32,
    ) -> H264CodecResult<()> {
        if header.nal_ref_idc == 0 {
            return Ok(());
        }
        let only_field = (header.field_pic_flag == Some(true))
            .then(|| Parity::of(header))
            .transpose()?;
        let capacity = sps.max_num_ref_frames.max(1) as usize;
        let slot = match &header.marking {
            RefMarking::None => return Err(invalid("missing H.264 reference picture marking")),
            RefMarking::Idr { long_term } => {
                if *long_term && sps.max_num_ref_frames == 0 {
                    return Err(invalid("long-term IDR with no reference frame capacity"));
                }
                self.refs.clear();
                self.long_limit = u64::from(*long_term);
                if *long_term {
                    Slot::Long(0)
                } else {
                    Slot::Short(0)
                }
            }
            RefMarking::Sliding => {
                self.slide(header.frame_num, sps)?;
                Slot::Short(header.frame_num)
            }
            RefMarking::Adaptive(ops) => self.adaptive(
                ops,
                header.frame_num,
                sps,
                only_field.map(|parity| CurrentField { parity, id }),
            )?,
        };
        if self.refs.len() >= capacity {
            return Err(invalid(
                "H.264 decoded picture buffer exceeds max_num_ref_frames",
            ));
        }
        if self.refs.iter().any(|r| r.slot == slot) {
            return Err(invalid("duplicate H.264 reference picture number"));
        }
        self.refs.push(Reference {
            slot,
            origin: Origin::Coded { id, fields },
            only_field,
        });
        Ok(())
    }

    fn slide(&mut self, frame_num: u16, sps: &Sps) -> H264CodecResult<()> {
        let capacity = sps.max_num_ref_frames.max(1) as usize;
        if self.refs.len() == capacity {
            let max = max_frame_num(sps)?;
            let oldest = self
                .refs
                .iter()
                .enumerate()
                .filter_map(|(i, r)| match r.slot {
                    Slot::Short(n) => Some((pic_num(n, frame_num, max), i)),
                    Slot::Long(_) => None,
                })
                .min()
                .ok_or_else(|| invalid("H.264 sliding window has no short-term reference"))?;
            self.refs.swap_remove(oldest.1);
        }
        Ok(())
    }

    fn adaptive(
        &mut self,
        ops: &[Mmco],
        frame_num: u16,
        sps: &Sps,
        field: Option<CurrentField>,
    ) -> H264CodecResult<Slot> {
        use Mmco::*;
        let max = max_frame_num(sps)?;
        let mut current = Slot::Short(frame_num);
        let mut limit_changed = false;
        let mut reset = false;
        if ops.contains(&Reset)
            && ops
                .iter()
                .any(|op| matches!(op, ForgetShort(_) | ForgetLong(_) | AssignLong { .. }))
        {
            return Err(invalid("H.264 MMCO 5 cannot occur with MMCO 1, 2 or 3"));
        }
        for &op in ops {
            match op {
                ForgetShort(diff)
                | AssignLong {
                    difference: diff, ..
                } => {
                    // CurrPicNum = 2*frame_num+1 for a field. Even differences
                    // select the same parity, odd differences the other one.
                    let units = if field.is_some() { 2 } else { 1 };
                    if diff == 0 || diff >= u64::from(max) * units {
                        return Err(invalid("invalid H.264 MMCO picture number difference"));
                    }
                    let target = i64::from(frame_num) - (diff / units) as i64;
                    let parity = field.map(|f| f.relative(diff.is_multiple_of(2)));
                    let index = self.refs.iter().position(|r| r.available(parity)
                        && matches!(r.slot, Slot::Short(n) if pic_num(n, frame_num,max) == target))
                        .ok_or_else(|| invalid("missing H.264 short-term MMCO target"))?;
                    let split = parity.is_some() && self.refs[index].only_field.is_none();
                    let old = self.take_reference(index, parity);
                    if let AssignLong { index, .. } = op {
                        // §7.4.3.3 notes 3–4. Test the pair at this command.
                        // MMCO 1 before promotion can leave a lone field.
                        // A later release cannot waive the other MMCO 3.
                        if split
                            && !ops.contains(&AssignLong {
                                difference: diff ^ 1,
                                index,
                            })
                        {
                            return Err(invalid("missing complementary H.264 MMCO 3"));
                        }
                        self.promote(old, index, current, field, ops)?;
                    }
                }
                ForgetLong(number) => {
                    let index = if field.is_some() { number / 2 } else { number };
                    let parity = field.map(|f| f.relative(!number.is_multiple_of(2)));
                    let i = self
                        .refs
                        .iter()
                        .position(|r| r.slot == Slot::Long(index) && r.available(parity))
                        .ok_or_else(|| invalid("missing H.264 long-term MMCO target"))?;
                    self.take_reference(i, parity);
                }
                SetMaxLongPlusOne(limit) => {
                    if limit_changed
                        || limit > sps.max_num_ref_frames
                        || matches!(current, Slot::Long(i) if i >= limit)
                    {
                        return Err(invalid("invalid H.264 MMCO long-term index limit"));
                    }
                    limit_changed = true;
                    self.long_limit = limit;
                    self.refs
                        .retain(|r| !matches!(r.slot, Slot::Long(i) if i >= limit));
                }
                Reset => {
                    if reset || matches!(current, Slot::Long(_)) {
                        return Err(invalid("invalid H.264 MMCO 5 order"));
                    }
                    reset = true;
                    self.refs.clear();
                    self.long_limit = 0;
                    // §7.4.3. The caller also supplies the adjusted POC.
                    current = Slot::Short(0);
                }
                MarkLong(index) => {
                    if matches!(current, Slot::Long(_)) {
                        return Err(invalid("repeated H.264 MMCO 6"));
                    }
                    let owner = field.map(|f| f.id);
                    self.claim_long(index, owner)?;
                    // Check capacity now, before later commands can release
                    // a different picture. A second field needs no new slot.
                    if self.other_pictures(owner) >= sps.max_num_ref_frames.max(1) as usize {
                        return Err(invalid("H.264 MMCO 6 exceeds reference frame capacity"));
                    }
                    current = Slot::Long(index);
                }
            }
        }
        Ok(current)
    }

    /// Split only within one adaptive marking sequence. Its result can
    /// retain a full pair or a single field, never two incompatible halves.
    fn take_reference(&mut self, index: usize, field: Option<Parity>) -> Reference {
        let entry = &mut self.refs[index];
        if let Some(parity) = field
            && entry.only_field.is_none()
        {
            entry.only_field = Some(parity.other());
            Reference {
                only_field: Some(parity),
                ..*entry
            }
        } else {
            self.refs.swap_remove(index)
        }
    }

    fn promote(
        &mut self,
        old: Reference,
        index: u64,
        current: Slot,
        field: Option<CurrentField>,
        ops: &[Mmco],
    ) -> H264CodecResult<()> {
        let id = old
            .id()
            .ok_or_else(|| invalid("H.264 MMCO 3 selects a non-existing frame"))?;
        let slot = Slot::Long(index);
        if field.is_some_and(|f| f.id == id) {
            if !ops.contains(&Mmco::MarkLong(index)) {
                return Err(invalid(
                    "H.264 MMCO 3 on the first field requires matching MMCO 6",
                ));
            }
        } else if current == slot {
            return Err(invalid("H.264 MMCO 3 would displace the current picture"));
        }
        self.claim_long(index, Some(id))?;
        if let Some(other) = self.refs.iter_mut().find(|r| r.slot == slot) {
            // The other field of this very picture was promoted earlier.
            other.only_field = None;
        } else {
            self.refs.push(Reference { slot, ..old });
        }
        Ok(())
    }

    // §§8.2.5.4.3 and 8.2.5.4.6 replace the old owner of an index,
    // except for a complementary field of the new owner.
    fn claim_long(&mut self, index: u64, owner: Option<u32>) -> H264CodecResult<()> {
        if index >= self.long_limit {
            return Err(invalid("invalid H.264 long-term reference index"));
        }
        self.refs
            .retain(|r| r.slot != Slot::Long(index) || r.id() == owner);
        Ok(())
    }

    fn other_pictures(&self, current: Option<u32>) -> usize {
        let mut count = 0;
        for (i, r) in self.refs.iter().enumerate() {
            // Two MMCO 3 commands can straddle MMCO 6. Each inferred
            // reference counts independently, even though it lacks an ID.
            if let Some(id) = r.id()
                && (Some(id) == current
                    || r.only_field.is_some() && self.refs[..i].iter().any(|p| p.id() == Some(id)))
            {
                continue;
            }
            count += 1;
        }
        count
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{fixture, ids};
    use super::*;
    use Mmco::*;
    use RefMarking::{Adaptive, Idr, Sliding};
    use RefModification::{Add, LongTerm, Subtract};

    fn start(capacity: u64, long_term: bool) -> (Dpb, SliceHeader, Sps) {
        let (mut h, mut sps) = fixture();
        sps.max_num_ref_frames = capacity;
        h.marking = Idr { long_term };
        let mut dpb = Dpb::default();
        dpb.mark(&h, &sps, [0; 2], 10).unwrap();
        h.idr_pic_id = None;
        h.slice_type = SliceType::P;
        h.marking = Sliding;
        h.active_refs = [capacity as u8, 0];
        (dpb, h, sps)
    }

    fn wrapped() -> (Dpb, SliceHeader, Sps) {
        let (mut dpb, mut h, sps) = start(3, true);
        for id in [14, 15, 16] {
            h.frame_num = (id % 16) as u16;
            dpb.mark(&h, &sps, [i64::from(id); 2], id).unwrap();
        }
        h.frame_num = 1;
        (dpb, h, sps)
    }

    #[test]
    fn field_mmco_uses_wrapped_pic_num_and_never_exposes_a_half_frame() {
        let (mut dpb, mut h, sps) = start(3, false);
        dpb.refs[0].slot = Slot::Short(14);
        // An ordinary reference frame can subsequently lose a single field.
        h.frame_num = 15;
        dpb.mark(&h, &sps, [3, 9], 11).unwrap();
        h.frame_num = 0;
        h.field_pic_flag = Some(true);
        h.bottom_field_flag = Some(false);
        // Drop the previous top field, wrapping through FrameNum 0.
        let top = Some(CurrentField {
            parity: Parity::Top,
            id: 12,
        });
        dpb.adaptive(&[ForgetShort(2)], h.frame_num, &sps, top)
            .unwrap();
        assert!(dpb.adaptive(&[ForgetShort(2)], 0, &sps, top).is_err());
        assert!(dpb.adaptive(&[ForgetShort(1)], 0, &sps, None).is_err());
        assert_eq!(dpb.lookup(Slot::Short(15), None).unwrap(), None);
        assert_eq!(
            dpb.lookup(Slot::Short(15), Some(Parity::Top)).unwrap(),
            None
        );
        let bottom = dpb
            .lookup(Slot::Short(15), Some(Parity::Bottom))
            .unwrap()
            .unwrap();
        assert_eq!((bottom.id(), bottom.poc()), (Some(11), Some(9)));
        h.slice_type = SliceType::B;
        h.active_refs = [3, 3];
        let b = dpb.field_lists(&h, &sps, 6, Parity::Top).unwrap();
        assert_eq!(ids(&b.lists)[0], [Some(10), Some(10), Some(11)]);
        assert_eq!(ids(&b.lists)[1], [Some(10), Some(11), Some(10)]);
        assert_eq!(b.target_field(1, 1), Some(Parity::Bottom));
        h.slice_type = SliceType::P;
        h.field_pic_flag = Some(false);
        h.bottom_field_flag = None;
        assert_eq!(
            ids(&dpb.lists(&h, &sps, 6).unwrap())[0],
            [Some(10), None, None]
        );
        h.modifications[0] = vec![Subtract(1)];
        assert_eq!(
            ids(&dpb.lists(&h, &sps, 6).unwrap())[0],
            [None, Some(10), None]
        );
        dpb.adaptive(&[ForgetShort(3)], 0, &sps, top).unwrap();
        assert_eq!(dpb.entries().count(), 1);
    }

    #[test]
    fn second_field_can_release_the_first_without_allocating_an_extra_slot() {
        let (mut dpb, mut h, sps) = start(2, false);
        h.field_pic_flag = Some(true);
        h.bottom_field_flag = Some(true);
        h.frame_num = 1;
        dpb.mark(&h, &sps, [0, 2], 11).unwrap();
        h.bottom_field_flag = Some(false);
        h.marking = Adaptive(vec![ForgetShort(1)]);
        dpb.finish_pair(&h, &sps, [3, 2], 11).unwrap();
        assert_eq!(dpb.entries().count(), 2);
        assert_eq!(
            dpb.entries().find(|r| r.id == 11).unwrap().only_field,
            Some(Parity::Top)
        );
        h.frame_num = 2;
        h.marking = Sliding;
        dpb.mark(&h, &sps, [4, 0], 12).unwrap();
        h.bottom_field_flag = Some(true);
        dpb.finish_pair(&h, &sps, [4, 5], 12).unwrap();
        assert_eq!(dpb.entries().count(), 2);
        assert!(dpb.entries().all(|r| r.id != 10));
        assert_eq!(
            ids(&dpb.field_lists(&h, &sps, 6, Parity::Bottom).unwrap().lists)[0],
            [Some(12), Some(12)]
        );
    }

    #[test]
    fn promotion_counts_a_split_reference_once_and_requires_both_fields() {
        let (base, mut h, sps) = start(2, false);
        h.field_pic_flag = Some(true);
        h.bottom_field_flag = Some(false);
        h.frame_num = 1;
        let top = AssignLong {
            difference: 2,
            index: 0,
        };
        let bottom = AssignLong {
            difference: 3,
            index: 0,
        };
        for ops in [
            vec![top],
            vec![top, ForgetLong(1)],
            vec![
                top,
                AssignLong {
                    difference: 3,
                    index: 1,
                },
            ],
            vec![MarkLong(0), top, bottom],
        ] {
            h.marking = Adaptive([vec![SetMaxLongPlusOne(2)], ops].concat());
            assert!(base.clone().mark(&h, &sps, [2, 0], 11).is_err());
        }
        for pair in [[top, bottom], [bottom, top]] {
            let mut dpb = base.clone();
            h.bottom_field_flag = Some(false);
            h.marking = Adaptive(vec![SetMaxLongPlusOne(2), pair[0], MarkLong(1), pair[1]]);
            dpb.mark(&h, &sps, [2, 0], 11).unwrap();
            h.bottom_field_flag = Some(true);
            h.marking = Adaptive(vec![MarkLong(1)]);
            dpb.finish_pair(&h, &sps, [2, 3], 11).unwrap();
            for (index, id) in [(0, 10), (1, 11)] {
                assert_eq!(
                    dpb.lookup(Slot::Long(index), None).unwrap().unwrap().id(),
                    Some(id)
                );
            }
        }
    }

    #[test]
    fn a_second_field_can_promote_or_release_its_short_term_sibling() {
        let (mut first, mut h, sps) = start(2, true);
        h.frame_num = 1;
        h.field_pic_flag = Some(true);
        h.bottom_field_flag = Some(false);
        first.mark(&h, &sps, [2, 0], 11).unwrap();
        h.bottom_field_flag = Some(true);
        let promote = AssignLong {
            difference: 1,
            index: 0,
        };
        for ops in [
            vec![MarkLong(0)],
            vec![promote],
            vec![promote, ForgetLong(0)],
            vec![SetMaxLongPlusOne(2), promote, MarkLong(1)],
        ] {
            h.marking = Adaptive(ops);
            assert!(first.clone().finish_pair(&h, &sps, [2, 3], 11).is_err());
        }
        for (op, remaining) in [(promote, None), (ForgetShort(1), Some(Parity::Bottom))] {
            for ops in [[op, MarkLong(0)], [MarkLong(0), op]] {
                let mut dpb = first.clone();
                h.marking = Adaptive(ops.to_vec());
                dpb.finish_pair(&h, &sps, [2, 3], 11).unwrap();
                // Index 0 no longer belongs to the previous IDR.
                assert_eq!(
                    dpb.entries().collect::<Vec<_>>(),
                    [RetainedReference {
                        id: 11,
                        slot: Slot::Long(0),
                        only_field: remaining
                    }]
                );
            }
        }
    }

    #[test]
    fn long_idr_requires_a_matching_second_assignment_even_after_release() {
        for first_bottom in [false, true] {
            let (mut h, mut sps) = fixture();
            sps.max_num_ref_frames = 2;
            h.field_pic_flag = Some(true);
            h.bottom_field_flag = Some(first_bottom);
            h.marking = Idr { long_term: true };
            let mut first = Dpb::default();
            first.mark(&h, &sps, [0, 1], 10).unwrap();
            h.bottom_field_flag = Some(!first_bottom);
            h.idr_pic_id = None;
            // From this field, the sibling has opposite parity (even LongTermPicNum).
            for bad in [
                Sliding,
                Adaptive(vec![ForgetLong(0)]),
                Adaptive(vec![ForgetLong(1), MarkLong(0)]),
                Adaptive(vec![SetMaxLongPlusOne(2), MarkLong(1)]),
            ] {
                h.marking = bad;
                assert!(first.clone().finish_pair(&h, &sps, [0, 1], 10).is_err());
            }
            h.marking = Adaptive(vec![ForgetLong(0), MarkLong(0)]);
            first.finish_pair(&h, &sps, [0, 1], 10).unwrap();
            let parity = Parity::of(&h).unwrap();
            assert_eq!(first.entries().next().unwrap().only_field, Some(parity));
            assert_eq!(first.lookup(Slot::Long(0), None).unwrap(), None);
            h.frame_num = 1;
            h.marking = Adaptive(vec![SetMaxLongPlusOne(0)]);
            first.mark(&h, &sps, [2, 3], 11).unwrap();
            assert_eq!(first.lookup(Slot::Long(0), Some(parity)).unwrap(), None);
        }
    }

    #[test]
    fn sliding_window_uses_wrapped_numbers_and_preserves_long_term_idr() {
        let (mut dpb, mut h, sps) = wrapped();
        h.active_refs = [4, 0];
        h.nal_ref_idc = 0;
        h.marking = RefMarking::None;
        dpb.mark(&h, &sps, [17; 2], 17).unwrap();
        for kind in [SliceType::P, SliceType::SP] {
            h.slice_type = kind;
            let [l0, l1] = ids(&dpb.lists(&h, &sps, 17).unwrap());
            assert_eq!(l0, [Some(16), Some(15), Some(10), None]);
            assert!(l1.is_empty());
        }
        for kind in [SliceType::I, SliceType::SI] {
            h.slice_type = kind;
            assert!(
                ids(&dpb.lists(&h, &sps, 17).unwrap())
                    .iter()
                    .all(Vec::is_empty)
            );
        }
    }

    #[test]
    fn b_lists_order_by_poc_swap_before_trimming_and_predict_independently() {
        let (mut dpb, mut h, sps) = start(5, true);
        for (id, poc) in [(1, 8), (2, 2), (3, 10), (4, 4)] {
            h.frame_num = id as u16;
            dpb.mark(&h, &sps, [poc; 2], id).unwrap();
        }
        h.frame_num = 5;
        h.slice_type = SliceType::B;
        h.active_refs = [5, 5];
        let [l0, l1] = ids(&dpb.lists(&h, &sps, 6).unwrap());
        assert_eq!(l0, [4, 2, 1, 3, 10].map(Some));
        assert_eq!(l1, [1, 3, 4, 2, 10].map(Some));
        h.active_refs = [1, 1];
        assert_eq!(
            ids(&dpb.lists(&h, &sps, 12).unwrap()),
            [vec![Some(3)], vec![Some(1)]]
        );
        h.modifications = [vec![Subtract(3)], vec![Subtract(1)]];
        assert_eq!(
            ids(&dpb.lists(&h, &sps, 6).unwrap()),
            [vec![Some(2)], vec![Some(4)]]
        );
        assert!(dpb.lists(&h, &sps, 4).is_err());
    }

    #[test]
    fn modifications_keep_prefix_duplicates_and_unresolved_slots() {
        let (dpb, mut h, sps) = wrapped();
        h.active_refs[0] = 5;
        h.modifications[0] = vec![Subtract(2), LongTerm(0), Add(1), Subtract(1), Subtract(16)];
        assert_eq!(
            ids(&dpb.lists(&h, &sps, 17).unwrap())[0],
            [15, 10, 16, 15, 15].map(Some)
        );
        h.modifications[0] = vec![Subtract(3), Add(1), LongTerm(1)];
        assert_eq!(
            ids(&dpb.lists(&h, &sps, 17).unwrap())[0],
            [None, Some(15), None, Some(16), Some(10)]
        );
        h.active_refs[0] = 1;
        h.modifications[0] = vec![LongTerm(0)];
        assert_eq!(ids(&dpb.lists(&h, &sps, 17).unwrap())[0], [Some(10)]);
        h.modifications[0] = vec![Add(u64::MAX)];
        assert!(dpb.lists(&h, &sps, 17).is_err());
    }

    #[test]
    fn adaptive_marking_promotes_replaces_discards_and_resets() {
        let (mut dpb, mut h, sps) = start(4, false);
        for (n, ops) in [
            (
                1,
                vec![
                    SetMaxLongPlusOne(3),
                    AssignLong {
                        difference: 1,
                        index: 2,
                    },
                ],
            ),
            (2, vec![MarkLong(1)]),
            (
                3,
                vec![AssignLong {
                    difference: 2,
                    index: 2,
                }],
            ),
        ] {
            h.frame_num = n;
            h.marking = Adaptive(ops);
            dpb.mark(&h, &sps, [i64::from(n); 2], u32::from(n)).unwrap();
        }
        h.frame_num = 4;
        assert_eq!(
            ids(&dpb.lists(&h, &sps, 4).unwrap())[0],
            [Some(3), Some(2), Some(1), None]
        );
        h.marking = Adaptive(vec![ForgetShort(1), ForgetLong(1)]);
        dpb.mark(&h, &sps, [4; 2], 4).unwrap();
        h.frame_num = 5;
        assert_eq!(
            ids(&dpb.lists(&h, &sps, 5).unwrap())[0],
            [Some(4), Some(1), None, None]
        );
        h.marking = Adaptive(vec![SetMaxLongPlusOne(1)]);
        dpb.mark(&h, &sps, [5; 2], 5).unwrap();
        h.frame_num = 6;
        assert_eq!(
            ids(&dpb.lists(&h, &sps, 6).unwrap())[0],
            [Some(5), Some(4), None, None]
        );
        h.marking = Adaptive(vec![Reset]);
        dpb.mark(&h, &sps, [0; 2], 6).unwrap();
        h.frame_num = 1;
        h.modifications[0] = vec![Subtract(1)];
        assert_eq!(
            ids(&dpb.lists(&h, &sps, 1).unwrap())[0],
            [Some(6), None, None, None]
        );
        assert_eq!(dpb.long_limit, 0);
    }

    #[test]
    fn mmco_addresses_negative_pic_nums_and_replaces_occupied_indices() {
        let (mut dpb, mut h, sps) = wrapped();
        h.marking = Adaptive(vec![
            AssignLong {
                difference: 2,
                index: 0,
            },
            ForgetShort(1),
        ]);
        dpb.mark(&h, &sps, [17; 2], 17).unwrap();
        h.frame_num = 2;
        assert_eq!(
            ids(&dpb.lists(&h, &sps, 18).unwrap())[0],
            [Some(17), Some(15), None]
        );
        h.marking = Adaptive(vec![MarkLong(0)]);
        dpb.mark(&h, &sps, [18; 2], 18).unwrap();
        h.frame_num = 3;
        assert_eq!(
            ids(&dpb.lists(&h, &sps, 19).unwrap())[0],
            [Some(17), Some(18), None]
        );
    }

    #[test]
    fn invalid_or_missing_marking_targets_cannot_produce_a_new_dpb() {
        let (mut dpb, mut h, sps) = start(2, true);
        h.frame_num = 1;
        dpb.mark(&h, &sps, [1; 2], 1).unwrap();
        h.frame_num = 2;
        for ops in [
            vec![],               // full without eviction
            vec![ForgetShort(2)], // frame 0 is long-term
            vec![ForgetLong(1)],
            vec![AssignLong {
                difference: 1,
                index: 1,
            }],
            vec![SetMaxLongPlusOne(3)],
            vec![SetMaxLongPlusOne(0), SetMaxLongPlusOne(1)],
            vec![MarkLong(0), SetMaxLongPlusOne(0)],
            vec![MarkLong(0), MarkLong(0)],
            vec![SetMaxLongPlusOne(2), MarkLong(1), ForgetShort(1)],
            vec![MarkLong(0), Reset],
            vec![Reset, Reset],
            vec![ForgetShort(1), Reset],
        ] {
            h.marking = Adaptive(ops);
            assert!(
                dpb.clone().mark(&h, &sps, [2; 2], 2).is_err(),
                "{:?}",
                h.marking
            );
        }
        let (mut dpb, mut h, sps) = start(1, true);
        h.frame_num = 1;
        assert!(dpb.mark(&h, &sps, [1; 2], 1).is_err());
    }
}
