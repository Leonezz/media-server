//! H.264 §§8.2.4–8.2.5. Retain reference metadata only. A list
//! describes available prediction pictures for a slice. Block-level choices
//! would require decoding the slice data.

use crate::{
    errors::H264CodecResult,
    slice::{Mmco, RefMarking, RefModification, SliceHeader, SliceType},
    sps::Sps,
};

use super::{FieldLists, Parity, SliceReferences, invalid, max_frame_num};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    Short(u16), // FrameNum, wrapped relative to each new picture
    Long(u64),  // LongTermFrameIdx
}

#[derive(Debug, Clone, Copy)]
struct Reference {
    slot: Slot,
    // §8.2.5.2 inferred frames have no captured identity. For POC type
    // zero they have no order count either, so B lists exclude them.
    poc: Option<i64>,
    id: Option<u32>,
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
#[derive(Default)]
struct Initial {
    lists: [Vec<Option<u32>>; 2],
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
    pub(super) fn entries(&self) -> impl Iterator<Item = (u32, Slot)> + '_ {
        self.refs
            .iter()
            .filter_map(|entry| Some((entry.id?, entry.slot)))
    }

    #[cfg(feature = "decode")]
    pub(super) fn len(&self) -> usize {
        self.refs.len()
    }

    /// §7.4.3 checks the whole gap against the original short-term set,
    /// even if an entry would be evicted before reaching its frame number.
    pub(super) fn check_gap(&self, first: u32, count: u32, modulus: u32) -> H264CodecResult<()> {
        if self.refs.iter().any(|r| {
            matches!(r.slot, Slot::Short(n) if
            (u32::from(n) + modulus - first) % modulus < count)
        }) {
            return Err(invalid("AVC frame_num gap overlaps a short-term reference"));
        }
        Ok(())
    }

    pub(super) fn infer(
        &mut self,
        frame_num: u16,
        sps: &Sps,
        poc: Option<i64>,
    ) -> H264CodecResult<()> {
        self.slide(frame_num, sps)?;
        self.refs.push(Reference {
            slot: Slot::Short(frame_num),
            poc,
            id: None,
        });
        Ok(())
    }

    fn initial(&self, header: &SliceHeader, sps: &Sps, poc: i64) -> H264CodecResult<Initial> {
        let mut lists = [Vec::new(), Vec::new()];
        let bi = match header.slice_type {
            SliceType::I | SliceType::SI => return Ok(Initial::default()),
            SliceType::P | SliceType::SP => false,
            SliceType::B => true,
        };
        if self.refs.iter().all(|entry| entry.id.is_none()) {
            return Err(invalid("no existing H.264 inter prediction reference"));
        }
        let max = max_frame_num(sps)?;
        let mut short = Vec::new();
        let mut long = Vec::new();
        for entry in &self.refs {
            match entry.slot {
                Slot::Short(n) => {
                    let key = if bi {
                        let Some(poc) = entry.poc else { continue };
                        poc
                    } else {
                        pic_num(n, header.frame_num, max)
                    };
                    short.push((key, entry.id));
                }
                Slot::Long(idx) => long.push((idx, entry.id)),
            }
        }
        short.sort_unstable_by_key(|&(key, _)| key);
        long.sort_unstable_by_key(|&(idx, _)| idx);
        // P/SP use descending PicNum. For B, split at the current POC,
        // then concatenate past (descending) and future (ascending) in the
        // order appropriate to each list. Long-term references always follow.
        let split = if bi {
            if short.windows(2).any(|w| w[0].0 == w[1].0) || short.iter().any(|&(p, _)| p == poc) {
                return Err(invalid("ambiguous H.264 reference picture order count"));
            }
            short.partition_point(|&(p, _)| p < poc)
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

    fn lookup(&self, slot: Slot) -> H264CodecResult<Option<u32>> {
        match self.refs.iter().find(|r| r.slot == slot) {
            Some(Reference { id: None, .. }) => Err(invalid(
                "H.264 list modification selects a non-existing frame",
            )),
            entry => Ok(entry.and_then(|r| r.id)),
        }
    }

    pub(super) fn lists(
        &self,
        header: &SliceHeader,
        sps: &Sps,
        poc: i64,
    ) -> H264CodecResult<[Vec<Option<u32>>; 2]> {
        let Initial {
            mut lists, swap, ..
        } = self.initial(header, sps, poc)?;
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
                    self.lookup(if long {
                        Slot::Long(n)
                    } else {
                        Slot::Short(n as u16)
                    })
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
        unpaired: Option<u32>,
    ) -> H264CodecResult<SliceReferences> {
        let initial = self.initial(h, sps, poc)?;
        let mut lists: [Vec<_>; 2] = Default::default();
        let mut targets: [Vec<_>; 2] = Default::default();
        let max = u64::from(max_frame_num(sps)?) * 2;
        for (i, frames) in initial.lists.iter().enumerate().take(list_count(h)) {
            let count = active(h, i, 32)?;
            let mut list = Vec::with_capacity(frames.len() * 2);
            let (short, long) = frames.split_at(initial.short_count);
            for part in [short, long] {
                let same = part
                    .iter()
                    .copied()
                    .filter(|&id| unpaired.is_none() || id != unpaired);
                let mut other = part.iter().copied();
                for id in same {
                    list.push(id.map(|v| (v, current)));
                    if let Some(id) = other.next() {
                        list.push(id.map(|v| (v, current.other())))
                    }
                }
                list.extend(other.map(|id| id.map(|v| (v, current.other()))));
            }
            if i == 1 && initial.swap && list.len() > 1 {
                list.swap(0, 1)
            }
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
                    Ok(self
                        .lookup(slot)?
                        .filter(|&id| parity != current || Some(id) != unpaired)
                        .map(|id| (id, parity)))
                },
            )?;
            for entry in list {
                lists[i].push(entry.map(|(id, _)| id));
                targets[i].push(entry.map(|(_, target)| target));
            }
        }
        Ok(SliceReferences {
            colour_plane_id: h.colour_plane_id,
            slice_type: h.slice_type,
            lists,
            field: Some(FieldLists { current, targets }),
        })
    }

    pub(super) fn finish_pair(&mut self, id: u32, poc: i64) -> H264CodecResult<()> {
        let first = self
            .refs
            .iter_mut()
            .find(|r| r.id == Some(id))
            .ok_or_else(|| invalid("unpaired H.264 field reference"))?;
        first.poc = Some(poc);
        Ok(())
    }

    pub(super) fn mark(
        &mut self,
        header: &SliceHeader,
        sps: &Sps,
        poc: i64,
        id: u32,
    ) -> H264CodecResult<()> {
        if header.nal_ref_idc == 0 {
            return Ok(());
        }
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
            RefMarking::Adaptive(ops) => self.adaptive(ops, header.frame_num, sps)?,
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
            poc: Some(poc),
            id: Some(id),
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

    fn adaptive(&mut self, ops: &[Mmco], frame_num: u16, sps: &Sps) -> H264CodecResult<Slot> {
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
                    if diff == 0 || diff >= u64::from(max) {
                        return Err(invalid("invalid H.264 MMCO picture number difference"));
                    }
                    let target = i64::from(frame_num) - diff as i64;
                    let index = self
                        .refs
                        .iter()
                        .position(|r| match r.slot {
                            Slot::Short(n) => pic_num(n, frame_num, max) == target,
                            Slot::Long(_) => false,
                        })
                        .ok_or_else(|| invalid("missing H.264 short-term MMCO target"))?;
                    let old = self.refs.swap_remove(index);
                    if let AssignLong { index, .. } = op {
                        if old.id.is_none() {
                            return Err(invalid("H.264 MMCO 3 selects a non-existing frame"));
                        }
                        self.release_long(index, current)?;
                        self.refs.push(Reference {
                            slot: Slot::Long(index),
                            ..old
                        });
                    }
                }
                ForgetLong(index) => {
                    let i = self
                        .refs
                        .iter()
                        .position(|r| r.slot == Slot::Long(index))
                        .ok_or_else(|| invalid("missing H.264 long-term MMCO target"))?;
                    self.refs.swap_remove(i);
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
                    self.release_long(index, current)?;
                    // The capacity constraint applies immediately at MMCO 6,
                    // even if a later command will free another slot.
                    if self.refs.len() as u64 >= sps.max_num_ref_frames.max(1) {
                        return Err(invalid("H.264 MMCO 6 exceeds reference frame capacity"));
                    }
                    current = Slot::Long(index);
                }
            }
        }
        Ok(current)
    }

    fn release_long(&mut self, index: u64, current: Slot) -> H264CodecResult<()> {
        if index >= self.long_limit || current == Slot::Long(index) {
            return Err(invalid("invalid H.264 long-term reference index"));
        }
        self.refs.retain(|r| r.slot != Slot::Long(index));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::fixture;
    use super::*;
    use Mmco::*;
    use RefMarking::{Adaptive, Idr, Sliding};
    use RefModification::{Add, LongTerm, Subtract};

    fn start(capacity: u64, long_term: bool) -> (Dpb, SliceHeader, Sps) {
        let (mut h, mut sps) = fixture();
        sps.max_num_ref_frames = capacity;
        h.marking = Idr { long_term };
        let mut dpb = Dpb::default();
        dpb.mark(&h, &sps, 0, 10).unwrap();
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
            dpb.mark(&h, &sps, i64::from(id), id).unwrap();
        }
        h.frame_num = 1;
        (dpb, h, sps)
    }

    #[test]
    fn sliding_window_uses_wrapped_numbers_and_preserves_long_term_idr() {
        let (mut dpb, mut h, sps) = wrapped();
        h.active_refs = [4, 0];
        h.nal_ref_idc = 0;
        h.marking = RefMarking::None;
        dpb.mark(&h, &sps, 17, 17).unwrap();
        for kind in [SliceType::P, SliceType::SP] {
            h.slice_type = kind;
            let [l0, l1] = dpb.lists(&h, &sps, 17).unwrap();
            assert_eq!(l0, [Some(16), Some(15), Some(10), None]);
            assert!(l1.is_empty());
        }
        for kind in [SliceType::I, SliceType::SI] {
            h.slice_type = kind;
            assert!(dpb.lists(&h, &sps, 17).unwrap().iter().all(Vec::is_empty));
        }
    }

    #[test]
    fn b_lists_order_by_poc_swap_before_trimming_and_predict_independently() {
        let (mut dpb, mut h, sps) = start(5, true);
        for (id, poc) in [(1, 8), (2, 2), (3, 10), (4, 4)] {
            h.frame_num = id as u16;
            dpb.mark(&h, &sps, poc, id).unwrap();
        }
        h.frame_num = 5;
        h.slice_type = SliceType::B;
        h.active_refs = [5, 5];
        let [l0, l1] = dpb.lists(&h, &sps, 6).unwrap();
        assert_eq!(l0, [4, 2, 1, 3, 10].map(Some));
        assert_eq!(l1, [1, 3, 4, 2, 10].map(Some));
        h.active_refs = [1, 1];
        assert_eq!(
            dpb.lists(&h, &sps, 12).unwrap(),
            [vec![Some(3)], vec![Some(1)]]
        );
        h.modifications = [vec![Subtract(3)], vec![Subtract(1)]];
        assert_eq!(
            dpb.lists(&h, &sps, 6).unwrap(),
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
            dpb.lists(&h, &sps, 17).unwrap()[0],
            [15, 10, 16, 15, 15].map(Some)
        );
        h.modifications[0] = vec![Subtract(3), Add(1), LongTerm(1)];
        assert_eq!(
            dpb.lists(&h, &sps, 17).unwrap()[0],
            [None, Some(15), None, Some(16), Some(10)]
        );
        h.active_refs[0] = 1;
        h.modifications[0] = vec![LongTerm(0)];
        assert_eq!(dpb.lists(&h, &sps, 17).unwrap()[0], [Some(10)]);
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
            dpb.mark(&h, &sps, i64::from(n), u32::from(n)).unwrap();
        }
        h.frame_num = 4;
        assert_eq!(
            dpb.lists(&h, &sps, 4).unwrap()[0],
            [Some(3), Some(2), Some(1), None]
        );
        h.marking = Adaptive(vec![ForgetShort(1), ForgetLong(1)]);
        dpb.mark(&h, &sps, 4, 4).unwrap();
        h.frame_num = 5;
        assert_eq!(
            dpb.lists(&h, &sps, 5).unwrap()[0],
            [Some(4), Some(1), None, None]
        );
        h.marking = Adaptive(vec![SetMaxLongPlusOne(1)]);
        dpb.mark(&h, &sps, 5, 5).unwrap();
        h.frame_num = 6;
        assert_eq!(
            dpb.lists(&h, &sps, 6).unwrap()[0],
            [Some(5), Some(4), None, None]
        );
        h.marking = Adaptive(vec![Reset]);
        dpb.mark(&h, &sps, 0, 6).unwrap();
        h.frame_num = 1;
        h.modifications[0] = vec![Subtract(1)];
        assert_eq!(
            dpb.lists(&h, &sps, 1).unwrap()[0],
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
        dpb.mark(&h, &sps, 17, 17).unwrap();
        h.frame_num = 2;
        assert_eq!(
            dpb.lists(&h, &sps, 18).unwrap()[0],
            [Some(17), Some(15), None]
        );
        h.marking = Adaptive(vec![MarkLong(0)]);
        dpb.mark(&h, &sps, 18, 18).unwrap();
        h.frame_num = 3;
        assert_eq!(
            dpb.lists(&h, &sps, 19).unwrap()[0],
            [Some(17), Some(18), None]
        );
    }

    #[test]
    fn invalid_or_missing_marking_targets_cannot_produce_a_new_dpb() {
        let (mut dpb, mut h, sps) = start(2, true);
        h.frame_num = 1;
        dpb.mark(&h, &sps, 1, 1).unwrap();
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
            assert!(dpb.clone().mark(&h, &sps, 2, 2).is_err(), "{:?}", h.marking);
        }
        let (mut dpb, mut h, sps) = start(1, true);
        h.frame_num = 1;
        assert!(dpb.mark(&h, &sps, 1, 1).is_err());
    }
}
