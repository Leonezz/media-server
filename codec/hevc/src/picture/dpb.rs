//! HEVC reference picture set derivation, marking and list construction.
//! Only metadata for the previous RPS and current picture is retained.

use super::{Reference, ReferenceTarget, SliceReferences, invalid};
use crate::{
    errors::HevcCodecResult,
    nalu::HevcNaluType,
    slice::{IndependentSlice, SliceRps, SliceSegment, SliceType},
};

#[derive(Clone, Copy, Debug)]
struct Entry {
    id: u32,
    poc: i64,
    temporal_id: u8,
    ty: HevcNaluType,
    long_term: bool,
    before_irap: bool,
    before_stsa: bool,
}

#[derive(Default, Clone, Debug)]
pub(super) struct Dpb(Vec<Entry>);

impl ReferenceTarget {
    fn conflicts(self, other: Self, modulus: i64) -> bool {
        use ReferenceTarget::*;
        match (self, other) {
            (LongTermLsb(a), LongTermLsb(b)) => a == b,
            (LongTermLsb(lsb), ShortTerm(poc) | LongTerm(poc))
            | (ShortTerm(poc) | LongTerm(poc), LongTermLsb(lsb)) => {
                poc.rem_euclid(modulus) == i64::from(lsb)
            }
            (ShortTerm(a) | LongTerm(a), ShortTerm(b) | LongTerm(b)) => a == b,
        }
    }
}

impl Dpb {
    pub(super) fn entries(&self) -> impl Iterator<Item = (u32, bool)> + '_ {
        self.0.iter().map(|entry| (entry.id, entry.long_term))
    }

    pub(super) fn pocs(&self) -> impl Iterator<Item = i64> + '_ {
        self.0.iter().map(|entry| entry.poc)
    }

    pub(super) fn contains(&self, poc: i64) -> bool {
        self.pocs().any(|value| value == poc)
    }

    pub(super) fn insert(&mut self, first: &SliceSegment, poc: i64, id: u32) {
        self.0.push(Entry {
            id,
            poc,
            temporal_id: first.temporal_id,
            ty: first.nal_type,
            long_term: false,
            before_irap: false,
            before_stsa: false,
        });
    }

    pub(super) fn resolve(
        &self,
        first: &SliceSegment,
        poc: i64,
        modulus: i64,
        set: &SliceRps,
    ) -> HevcCodecResult<(Vec<Reference>, Self)> {
        use ReferenceTarget::*;
        let count = set.short_term.len() + set.long_term.len();
        let extra = usize::from(first.pps.two_versions(&first.sps));
        if count + extra >= usize::from(first.sps.max_dec_pic_buffering) {
            return Err(invalid("HEVC RPS exceeds SPS decoded picture buffer"));
        }
        let mut next = Self(Vec::with_capacity(count + 1));
        let mut rps = Vec::with_capacity(count);
        // Mark long-term targets first. An LSB alone must uniquely identify
        // a retained picture. Never infer its MSB from the nearest wrap.
        for lt in &set.long_term {
            let target = match lt.delta_msb_cycle {
                Some(cycles) => LongTerm(
                    poc - poc.rem_euclid(modulus) - i64::from(cycles) * modulus
                        + i64::from(lt.poc_lsb),
                ),
                None => LongTermLsb(lt.poc_lsb),
            };
            let mut matches = self.0.iter().copied().filter(|entry| match target {
                LongTerm(value) => value == entry.poc,
                _ => entry.poc.rem_euclid(modulus) == i64::from(lt.poc_lsb),
            });
            let entry = matches.next();
            if matches.next().is_some() {
                return Err(invalid("ambiguous HEVC long-term POC LSB"));
            }
            next.retain(first, poc, entry, lt.used, true)?;
            rps.push(Reference {
                target,
                used: lt.used,
                id: entry.map(|e| e.id),
            });
        }
        for st in &set.short_term {
            let target = poc + i64::from(st.delta_poc);
            let entry = self
                .0
                .iter()
                .copied()
                .find(|e| !e.long_term && e.poc == target);
            next.retain(first, poc, entry, st.used, false)?;
            rps.push(Reference {
                target: ShortTerm(target),
                used: st.used,
                id: entry.map(|e| e.id),
            });
        }
        // Reject duplicate signalled targets even if neither picture was captured.
        for (i, lt) in rps.iter().take(set.long_term.len()).enumerate() {
            if rps[i + 1..]
                .iter()
                .any(|other| lt.target.conflicts(other.target, modulus))
            {
                return Err(invalid("overlapping HEVC long-term reference targets"));
            }
        }
        // Keep short-term deltas in S0/S1 order and LT in signalled order.
        rps.rotate_left(set.long_term.len());
        Ok((rps, next))
    }

    fn retain(
        &mut self,
        first: &SliceSegment,
        poc: i64,
        entry: Option<Entry>,
        used: bool,
        long_term: bool,
    ) -> HevcCodecResult<()> {
        use HevcNaluType::*;
        let Some(mut entry) = entry else {
            return Ok(());
        };
        if entry.poc == poc || self.0.iter().any(|e| e.poc == entry.poc) {
            return Err(invalid("duplicate HEVC reference picture"));
        }
        let ty = first.nal_type;
        let tid = first.temporal_id;
        let prior = entry.before_irap || entry.ty.is_rasl() || entry.ty.is_radl();
        if ty.is_irap() {
            if prior {
                return Err(invalid(
                    "HEVC CRA retains a picture preceding the prior IRAP",
                ));
            }
            entry.before_irap = true;
        }
        if matches!(ty, StsaR | StsaN) && entry.temporal_id == tid {
            entry.before_stsa = true;
        }
        if matches!(ty, TsaR | TsaN) && entry.temporal_id >= tid {
            return Err(invalid("invalid HEVC TSA reference set"));
        }
        if used
            && (entry.temporal_id > tid
                || (entry.temporal_id == tid && (entry.ty.is_slnr() || entry.before_stsa))
                || (ty.is_radl() && (entry.before_irap || entry.ty.is_rasl())))
        {
            return Err(invalid(
                "invalid HEVC prediction across temporal layers or random access",
            ));
        }
        if !ty.is_irap() && !ty.is_radl() && !ty.is_rasl() && prior {
            return Err(invalid(
                "HEVC trailing picture retains a pre-IRAP or leading picture",
            ));
        }
        entry.long_term = long_term;
        self.0.push(entry);
        Ok(())
    }
}

pub(super) fn lists(
    header: &IndependentSlice,
    rps: &[Reference],
    current: Option<u32>,
) -> HevcCodecResult<SliceReferences> {
    let mut result = SliceReferences {
        slice_type: header.slice_type,
        dependent: false,
        lists: [Vec::new(), Vec::new()],
    };
    let n = match header.slice_type {
        SliceType::I => return Ok(result),
        SliceType::P => 1,
        SliceType::B => 2,
    };
    // The RPS places StCurrBefore before StCurrAfter. Swap only those
    // groups for L1. Unlike AVC there is no identical-list swap.
    let mut curr: Vec<_> = rps.iter().filter(|r| r.used).map(|r| r.id).collect();
    if current.is_some() {
        curr.push(current);
    }
    if curr.is_empty() {
        return Err(invalid("HEVC inter slice has no current references"));
    }
    for i in 0..n {
        if i == 1 {
            let short = header.rps.short_term.iter().filter(|p| p.used).count();
            let before = header
                .rps
                .short_term
                .iter()
                .filter(|p| p.used && p.delta_poc < 0)
                .count();
            curr[..short].rotate_left(before);
        }
        let count = usize::from(header.active_refs[i]);
        let edits = &header.modifications[i];
        if !(1..=15).contains(&count) || (!edits.is_empty() && edits.len() != count) {
            return Err(invalid("invalid HEVC reference list length"));
        }
        for slot in 0..count {
            let idx = edits
                .get(slot)
                .map_or(slot % curr.len(), |&edit| usize::from(edit));
            let reference = curr
                .get(idx)
                .ok_or_else(|| invalid("invalid HEVC list modification"))?;
            result.lists[i].push(*reference);
        }
        // (8-9) Only an unmodified L0 reserves its last active slot.
        if i == 0 && current.is_some() && edits.is_empty() && curr.len() > count {
            result.lists[i][count - 1] = current;
        }
    }
    Ok(result)
}
