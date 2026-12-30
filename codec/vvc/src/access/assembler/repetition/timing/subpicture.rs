//! H.266 D.7.2. Presence in the first AU and persistence of a prior
//! declaration are different. In particular, a replacement in the first
//! AU must be resolved before checking inherited SLI against new SPSs.
use super::{BpLimits, BpPictures, Ols, TimingOls};
use crate::{
    VvcAccessUnitAssembler, VvcCodecError, VvcCodecResult, VvcLayerId,
    access::{VvcSequenceHeader, layers::bit},
    params::MAX_TEMPORAL_ID,
};
use bytes::Bytes;
use codec_h26x::VvcSubpictureLevelSummary as Summary;
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};
use wire_codec::WireCodecError;

#[derive(Clone, Copy)]
pub(in crate::access) struct SliLayer {
    pub count: u16,
    all_treated: bool,
    level: Option<u8>,
}

impl SliLayer {
    pub(in crate::access) fn sequence(sps: &VvcSequenceHeader) -> Self {
        let regions = sps.subpictures.as_ref().map(|s| s.regions.as_slice());
        Self {
            count: regions.map_or(1, |r| r.len() as u16),
            // 7.4.3.4 infers the flag as one for independent subpictures.
            all_treated: regions.is_none_or(|r| {
                r.iter()
                    .all(|s| s.sps_subpic_treated_as_pic_flag != Some(false))
            }),
            level: sps
                .prefix
                .profile_tier_level
                .as_ref()
                .map(|p| p.general_level_idc),
        }
    }
}

// An OLS index in a replacement VPS need not identify the same target.
// Do not compare changing HRD or PTL fields as part of its identity.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Target {
    layers: u64,
    outputs: u64,
    ordinary: [u64; MAX_TEMPORAL_ID as usize + 1],
}

impl Target {
    fn resolve(map: &TimingOls, id: u16, cvs: u64) -> Option<Self> {
        match &map.entries {
            Some(entries) => {
                let ols = entries.get(usize::from(id))?;
                (ols.layers & !cvs == 0).then_some(Self {
                    layers: ols.layers,
                    outputs: ols.outputs,
                    ordinary: ols.ordinary,
                })
            }
            None => (id == 0 && cvs != 0).then_some(Self {
                layers: cvs,
                outputs: cvs,
                ordinary: [0; MAX_TEMPORAL_ID as usize + 1],
            }),
        }
    }
}

#[derive(Clone)]
struct Binding {
    target: Target,
    value: usize,
    summary: Option<Summary>,
    announced: bool,
    single: u64,
    count: Option<u16>,
}

pub(super) struct Scope<'a, 'p> {
    pub map: &'a TimingOls,
    pub layers: u64,
    pub limits: BpLimits,
    pub pictures: Option<&'a mut BpPictures<'p>>,
}

type Conflict = (VvcLayerId, VvcCodecError);

pub(super) fn check_parameters(
    limits: BpLimits,
    ols: Option<&Ols>,
    sli: Summary,
) -> VvcCodecResult<()> {
    if sli.sli_max_sublayers_minus1 != limits.max_tid {
        return Err(VvcCodecError::picture(
            "SLI sublayer count differs from VPS",
        ));
    }
    // The other zero-fraction condition concerns the entire bitstream.
    // An AU or an extracted OLS may simply omit a singleton layer.
    if limits.single_layer && sli.nonzero_single_layer_fraction {
        return Err(VvcCodecError::picture("nonzero single-layer SLI fraction"));
    }
    if ols
        .and_then(|o| o.level)
        .is_some_and(|l| l != u8::from(sli.general_level_idc))
    {
        return Err(VvcCodecError::picture("SLI general level differs from OLS"));
    }
    Ok(())
}

impl Scope<'_, '_> {
    fn check(&mut self, id: u16, binding: &Binding) -> Result<Option<u16>, Conflict> {
        let Some(sli) = binding.summary else {
            // Byte agreement still applies. The invalid optional payload
            // has only a local diagnostic, not usable level parameters.
            return Ok(None);
        };
        let mut count = binding.count;
        let layers = binding.target.layers;
        let ols = self
            .map
            .entries
            .as_ref()
            .and_then(|m| m.get(usize::from(id)));
        check_parameters(self.limits, ols, sli).map_err(|e| {
            let first = VvcLayerId::try_from(layers.trailing_zeros() as u8).expect("nonempty OLS");
            (first, e)
        })?;
        let level = u8::from(sli.general_level_idc);
        if let Some(pictures) = self.pictures.as_deref_mut() {
            pictures.check_levels(layers, ols, |layer, sps| {
                if ols.is_none() && sps.level.is_some_and(|l| l != level) {
                    return Err(VvcCodecError::picture("SLI general level differs from SPS"));
                }
                if (sps.count == 1) != (binding.single & bit(layer) != 0) {
                    return Err(VvcCodecError::picture(
                        "SLI layer changed subpicture partitioning",
                    ));
                }
                if sps.count > 1 {
                    if !sps.all_treated {
                        return Err(VvcCodecError::picture(
                            "SLI requires independent subpicture treatment",
                        ));
                    }
                    if *count.get_or_insert(sps.count) != sps.count {
                        return Err(VvcCodecError::picture(
                            "SLI subpicture count differs from SPS",
                        ));
                    }
                }
                Ok(())
            })?;
        }
        Ok(count)
    }
}

#[derive(Clone, Default)]
struct Table {
    // Intern once per distinct payload, not once for every selected OLS.
    values: HashMap<Bytes, usize>,
    bindings: BTreeMap<u16, Binding>,
    incoming: HashMap<Bytes, usize>,
}

impl Table {
    fn intern(&mut self, raw: Bytes) -> usize {
        if let Some(&id) = self.values.get(&raw) {
            return id;
        }
        let next = self.values.len() + self.incoming.len();
        *self.incoming.entry(raw).or_insert(next)
    }

    fn compact(&mut self, max: usize) -> VvcCodecResult<()> {
        // At most one old and one new entry per OLS. Only keep bytes that
        // survive this first AU. Detach each new payload from the NAL once.
        let mut mapping = vec![None; self.values.len() + self.incoming.len()];
        let mut next = 0;
        for b in self.bindings.values_mut() {
            b.value = *mapping[b.value].get_or_insert_with(|| {
                next += 1;
                next - 1
            });
        }
        // Do not hash or copy the inherited payloads again on every IDR.
        let mut bytes = 0usize;
        self.values.retain(|data, old| {
            let Some(new) = mapping[*old] else {
                return false;
            };
            *old = new;
            bytes = bytes.saturating_add(data.len());
            true
        });
        for (raw, old) in std::mem::take(&mut self.incoming) {
            let Some(id) = mapping[old] else { continue };
            bytes = bytes.saturating_add(raw.len());
            if bytes > max {
                return Err(WireCodecError::LengthOverflow { value: bytes, max }.into());
            }
            self.values.insert(Bytes::copy_from_slice(&raw), id);
        }
        Ok(())
    }
}

#[derive(Clone, Default)]
pub(super) struct History {
    table: Option<Arc<Table>>,
    first: bool,
}

impl History {
    pub(super) fn begin(&mut self, map: &TimingOls, layers: u64, first: bool) {
        self.first = first;
        if first && let Some(table) = &mut self.table {
            let t = Arc::make_mut(table);
            t.bindings.retain(|&id, b| {
                b.announced = false;
                Target::resolve(map, id, layers) == Some(b.target)
            });
            if t.bindings.is_empty() {
                self.table = None;
            }
        }
    }

    pub(super) fn observe(
        &mut self,
        scope: &mut Scope<'_, '_>,
        ids: &[u16],
        single: u64,
        raw: Bytes,
        summary: Option<Summary>,
    ) -> VvcCodecResult<()> {
        let (map, layers) = (scope.map, scope.layers);
        let mut targets = ids
            .iter()
            .filter_map(|&id| Target::resolve(map, id, layers).map(|t| (id, t)))
            .peekable();
        if targets.peek().is_none() {
            return Ok(());
        }
        if !self.first {
            let table = self.table.as_deref();
            let value = table.and_then(|t| t.values.get(&raw));
            for (id, _) in targets {
                let Some(b) = table
                    .and_then(|t| t.bindings.get(&id))
                    .filter(|b| b.announced)
                else {
                    return Err(VvcCodecError::picture("SLI missing in first AU"));
                };
                if value != Some(&b.value) {
                    return Err(VvcCodecError::picture("different SLI in one CVS"));
                }
            }
            return Ok(());
        }
        let table = Arc::make_mut(self.table.get_or_insert_with(Arc::default));
        let value = table.intern(raw);
        for (id, target) in targets {
            if table.bindings.get(&id).is_some_and(|b| b.announced) {
                continue; // D.2.2 already checked all copies in this AU.
            }
            let mut b = Binding {
                target,
                summary,
                value,
                announced: true,
                single: single & target.layers,
                count: summary.and_then(|s| s.explicit_subpictures),
            };
            if let Some(old) = table.bindings.get(&id)
                && old.value == value
            {
                // A byte-identical resignal does not end persistence.
                b.count = old.count;
                b.single = old.single;
            }
            b.count = scope.check(id, &b).map_err(|(_, e)| e)?;
            table.bindings.insert(id, b);
        }
        Ok(())
    }

    pub(super) fn finish(&mut self, scope: &mut Scope<'_, '_>) -> Result<(), Conflict> {
        let Some(active) = self.table.as_mut() else {
            return Ok(());
        };
        if self.first {
            let table = Arc::make_mut(active);
            for (&id, b) in &mut table.bindings {
                if !b.announced {
                    b.count = scope.check(id, b)?;
                }
            }
            table
                .compact(VvcAccessUnitAssembler::<()>::MAX_UNIT_BYTES)
                .map_err(|error| {
                    let first = VvcLayerId::try_from(scope.layers.trailing_zeros() as u8)
                        .expect("nonempty CVS");
                    (first, error)
                })?;
        } else {
            // Projection can exclude a layer from earlier AUs. Save the
            // first proven count without copying state on normal P pictures.
            let mut updates = Vec::new();
            for (&id, b) in &active.bindings {
                if Target::resolve(scope.map, id, scope.layers) != Some(b.target) {
                    // The physical sequence checks VPS replacement separately.
                    continue;
                }
                let count = scope.check(id, b)?;
                if count != b.count {
                    updates.push((id, count));
                }
            }
            if !updates.is_empty() {
                let table = Arc::make_mut(active);
                for (id, count) in updates {
                    table.bindings.get_mut(&id).expect("active SLI").count = count;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_payload_limit_charges_only_distinct_live_bytes() {
        let owner = Bytes::from(vec![0x55; 1024]);
        let mut table = Table::default();
        let first = table.intern(owner.slice(..2));
        let target = Target::resolve(&TimingOls::INFERRED, 0, 1).unwrap();
        for id in 0..=256 {
            assert_eq!(table.intern(owner.slice(2..4)), first);
            table.bindings.insert(
                id,
                Binding {
                    target,
                    value: first,
                    summary: None,
                    announced: true,
                    single: 1,
                    count: None,
                },
            );
        }
        assert_eq!(table.incoming.len(), 1);
        assert!(table.clone().compact(1).is_err());
        table.compact(2).unwrap();
        let prior = table.values.keys().next().unwrap().as_ptr();
        assert_ne!(prior, owner.as_ptr());
        assert_eq!(table.intern(owner.slice(..2)), first);
        table.compact(2).unwrap();
        assert_eq!(table.values.keys().next().unwrap().as_ptr(), prior);
        let second = table.intern(Bytes::from_static(&[0x66; 2]));
        table.bindings.get_mut(&0).unwrap().value = second;
        assert!(table.clone().compact(3).is_err());
        table.clone().compact(4).unwrap();
        // The prior bytes no longer count when all OLSs replace them.
        table.bindings.retain(|&id, _| id == 0);
        table.compact(2).unwrap();
        assert_eq!(table.values.len(), 1);
        assert!(table.incoming.is_empty());
        assert_eq!(table.intern(Bytes::from_static(&[0x66; 2])), 0);
    }
}
