//! H.274 §§8.11.2 and 8.24.2 constrain active entries, independently
//! of whether an inter CU actually used a particular reference.
use super::{
    Input, OutputError, OutputResult, Picture, Sequence, VvcCodecError, VvcOrderSignal,
    VvcReferenceSource, VvcReferenceTarget, VvcSliceReferences,
};
use codec_h26x::VvcExtendedDrap;
use std::{collections::HashMap, sync::Arc};

// §8.24.1 has a 16-bit id_minus1. Bound the whole selected OLS to one
// such domain, independent of the number of layers or refresh periods.
const MAX_EDRAPS: usize = 1 << 16;

#[derive(Clone, Copy, Debug)]
struct Record {
    poc: i32,
    info: VvcExtendedDrap,
    // One bit per declared slot. Inactive entries impose no dependencies.
    used: u8,
}

struct Resolved {
    used: u8,
    allowed: [Option<i32>; 8],
    leading: bool,
}

/// Rules established by the current whole picture. The exception lists
/// are only needed when relating it to pictures already in the DPB.
#[derive(Default)]
pub(super) struct Following {
    drap: Option<i32>,
    extended: Option<Resolved>,
}

#[derive(Clone, Copy, Debug, Default)]
enum Limit {
    #[default]
    Open,
    After(i32),
    All,
}

/// Per real DPB slot, within one layer and CLVS. Restrictions on later
/// active uses intersect, so one POC threshold suffices across many RAPs.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Slot {
    limit: Limit,
    rap: bool,
    precedes_following: bool,
}

impl Slot {
    pub fn new(current: &Following) -> Self {
        Self {
            rap: current.drap.is_some() || current.extended.is_some(),
            ..Self::default()
        }
    }

    fn restrict_after(&mut self, poc: i32) {
        self.limit = match self.limit {
            Limit::Open => Limit::After(poc),
            Limit::After(prior) => Limit::After(prior.min(poc)),
            Limit::All => Limit::All,
        };
    }

    pub fn permits(&self, poc: i32) -> bool {
        match self.limit {
            Limit::Open => true,
            Limit::After(rap) => poc <= rap,
            Limit::All => false,
        }
    }

    pub fn observe(
        &mut self,
        prior: i32,
        pending: bool,
        current: &mut Self,
        poc: i32,
        rules: &Following,
    ) -> Result<(), VvcCodecError> {
        // The RAP decoded first but the new reference precedes it on
        // output. Such a RAP must still be pending. Once bumped, the
        // existing output watermark already excludes this reordering.
        if pending && prior > poc {
            if self.precedes_following {
                return Err(VvcCodecError::picture(
                    "picture precedes an EDRAP predecessor in output order",
                ));
            }
            if self.rap {
                current.restrict_after(prior);
            }
        }
        // Conversely, this slot precedes a new RAP in decoding order.
        // The extra leading-picture restriction applies only to EDRAP's
        // own exceptions, even when a DRAP indication is also present.
        if rules.drap.is_some_and(|irap| irap != prior) {
            self.restrict_after(poc);
        }
        if let Some(extended) = &rules.extended {
            self.precedes_following |= pending && extended.leading;
            if !extended.allowed.contains(&Some(prior)) {
                if extended.leading {
                    self.limit = Limit::All;
                } else {
                    self.restrict_after(poc);
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct History {
    irap_uses_reference: bool,
    // Key by id_minus1, so RapPicId 65536 is distinct from IRAP 0.
    // Snapshots share the table until a new EDRAP is committed.
    records: Option<Arc<HashMap<u16, Record>>>,
}

impl History {
    pub fn len(&self) -> usize {
        self.records.as_ref().map_or(0, |m| m.len())
    }

    fn resolve(
        &self,
        irap: i32,
        info: VvcExtendedDrap,
        references: impl Iterator<Item = i32>,
    ) -> Result<Resolved, &'static str> {
        if self
            .records
            .as_ref()
            .is_some_and(|m| m.contains_key(&info.edrap_rap_id_minus1))
        {
            return Err("duplicate EDRAP identifier for the same IRAP");
        }
        let ids = info.reference_ids();
        let mut allowed = [None; 8];
        for (i, &target) in ids.iter().enumerate() {
            if target == 0 {
                if self.irap_uses_reference {
                    return Err("listed IRAP has a same-layer dependency");
                }
                allowed[i] = Some(irap);
            } else if let Some(prior) = self.records.as_ref().and_then(|m| m.get(&(target - 1))) {
                // Every used ID resolved to a previously decoded picture
                // when this record was created. Check inclusion, not numeric
                // ID order, even for a listed picture not used by this PU.
                for (j, dep) in prior.info.reference_ids().iter().enumerate() {
                    if prior.used & (1 << j) != 0 && !ids.contains(dep) {
                        return Err("EDRAP list omits a listed picture's active dependency");
                    }
                }
                allowed[i] = Some(prior.poc);
            }
        }
        let mut used = 0u8;
        for poc in references {
            let Some(slot) = allowed.iter().position(|&p| p == Some(poc)) else {
                return Err("EDRAP active reference outside referenceablePictures");
            };
            used |= 1 << slot;
        }
        Ok(Resolved {
            used,
            allowed,
            leading: info.edrap_leading_pictures_decodable_flag,
        })
    }

    fn insert(&mut self, record: Record, others: usize) -> Result<(), VvcCodecError> {
        if self.len() + others >= MAX_EDRAPS {
            return Err(VvcCodecError::unsupported("EDRAP history budget"));
        }
        let records = self.records.get_or_insert_with(Default::default);
        Arc::make_mut(records).insert(record.info.edrap_rap_id_minus1, record);
        Ok(())
    }
}

fn active<T>(slices: &[VvcSliceReferences<T>]) -> impl Iterator<Item = i32> + '_ {
    slices
        .iter()
        .flat_map(|s| s.lists.iter().flatten())
        .filter_map(|r| {
            if r.active
                && !matches!(r.target, VvcReferenceTarget::InterLayer { .. })
                && let VvcReferenceSource::Picture { poc, .. } = r.source
            {
                Some(poc)
            } else {
                None
            }
        })
}

pub(super) fn check<T: Copy>(
    sequence: &mut Sequence,
    input: &Input<'_>,
    picture: &Picture,
    references: &[VvcSliceReferences<T>],
    id: T,
) -> OutputResult<T, Following> {
    let mut following = Following::default();
    if picture.role.kind.refresh().is_some() {
        // Only a common, established IRAP association can prove the
        // identity and uniqueness of EDRAPs in a particular interval.
        sequence.edraps = History {
            irap_uses_reference: sequence.associated_irap().is_some()
                && active(references).next().is_some(),
            records: None,
        };
    }
    for binding in input.raps {
        let slices = &references[binding.slices.clone()];
        let irap = sequence.previous_irap(binding.region);
        if let Some(nal) = binding.drap
            && active(slices).any(|poc| Some(poc) != irap)
        {
            return Err(OutputError::Signal {
                id,
                signal: VvcOrderSignal::DependentRap(nal),
                reason: "DRAP active reference is not the associated IRAP",
            });
        }
        // H.274 §3.47. Use only established output pictures and whole
        // picture identities for constraints that compare output order.
        if binding.region.is_none() && picture.output && binding.drap.is_some() {
            following.drap = sequence.associated_irap();
        }
        let Some((nal, info)) = binding.extended else {
            continue;
        };
        if binding.region.is_none()
            && let Some(anchor) = sequence.associated_irap()
        {
            let resolved = sequence
                .edraps
                .resolve(anchor, info, active(slices))
                .map_err(|reason| OutputError::Signal {
                    id,
                    signal: VvcOrderSignal::DependentRap(nal),
                    reason,
                })?;
            sequence.edraps.insert(
                Record {
                    poc: picture.poc,
                    info,
                    used: resolved.used,
                },
                input.other_edraps,
            )?;
            // The exception list contains only pictures present in this
            // CLVS. An unobserved ID grants no exception to a known DPB
            // picture and cannot cancel the independent output constraints.
            if picture.output {
                following.extended = Some(resolved);
            }
        } else if info.reference_ids().iter().all(|&target| target == 0)
            && active(slices).any(|poc| Some(poc) != irap)
        {
            // A subpicture signal or an unresolved association after
            // GDR must not create a whole-picture identity. A list of
            // only zero still cannot name a real non-IRAP reference.
            return Err(OutputError::Signal {
                id,
                signal: VvcOrderSignal::DependentRap(nal),
                reason: "EDRAP reference does not match the indicated IRAP",
            });
        }
    }
    Ok(following)
}
