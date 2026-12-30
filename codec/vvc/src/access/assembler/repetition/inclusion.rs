//! H.274 §8.7.2. A PSII guarantee is about the CLVS in decoding order.
//! Keep availability even before a declaration, which can arrive late.
use super::{PictureTargets, bit};
use crate::{
    VvcCodecError, VvcLayerId, VvcNalUnit, VvcNaluType, VvcPpsPrefix, VvcSpsPrefix,
    access::{assembler::CodedPicture, config::Slot, splitter::PhysicalPu},
};

/// Evidence for this layer. A declaration is not proof that a particular
/// picture is independently decodable or that an external snapshot is valid.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VvcParameterSetsInclusionInfo {
    /// A whole-picture declaration of 1 was observed in this CLVS so far.
    /// Zero makes no assertion and cannot retract an earlier guarantee.
    pub self_contained_signalled: bool,
    /// A complete declaration applying to the whole picture in this AU only.
    pub update: Option<codec_h26x::VvcParameterSetsInclusion>,
    /// This AU's NAL index and logical RBSP payload byte offset, including
    /// partial coverage. Physical AUs retain pre-extraction coordinates.
    pub source: Option<(usize, u32)>,
}

impl PictureTargets {
    pub(in crate::access) fn parameter_sets_inclusion(
        &self,
        layer: VvcLayerId,
        physical: bool,
    ) -> VvcParameterSetsInclusionInfo {
        VvcParameterSetsInclusionInfo {
            self_contained_signalled: self.self_contained & bit(layer) != 0,
            update: self.inclusion.local(layer).and_then(|(_, _, value)| value),
            source: self.inclusion.source(layer, physical),
        }
    }
}

// Both the physical splitter and the slice reader already know the PH chain.
// Only the latter has the full PH and slice headers needed to identify APSs.
#[derive(Clone, Copy)]
pub(in crate::access) struct References {
    vps: u8,
    pub(in crate::access) sps: u8,
    pps: u8,
    mixed: bool,
}

impl References {
    pub(in crate::access) fn new(sps: &VvcSpsPrefix, pps: &VvcPpsPrefix) -> Self {
        Self {
            vps: sps.sps_video_parameter_set_id,
            sps: sps.sps_seq_parameter_set_id,
            pps: pps.pps_pic_parameter_set_id,
            mixed: pps.pps_mixed_nalu_types_in_pic_flag,
        }
    }
}

#[derive(Clone)]
struct Availability {
    slot: Slot,
    tid: u8,
    // Presence in PUs of each CLVS (§3.28), independent of the NAL layer.
    present: u64,
    // STSA barriers after this occurrence, one per layer at this TID.
    before_stsa: u64,
}

#[derive(Default, Clone)]
pub(in crate::access) struct History {
    // Bounded by the parameter ID spaces. No payload, AU or picture is retained.
    slots: Vec<Availability>,
    known_start: u64,
    first_irap: u64,
    missing: u64,
    stale: u64,
    claimed: u64,
}

type Failure = (usize, VvcCodecError);

impl History {
    pub(in crate::access) fn physical<T>(
        &mut self,
        targets: &mut PictureTargets,
        pictures: &[PhysicalPu],
        units: &[(VvcNalUnit, T)],
    ) -> Result<(), Failure> {
        for (i, pu) in pictures.iter().enumerate() {
            let end = pictures.get(i + 1).map_or(units.len(), |p| p.start);
            self.observe(
                targets,
                pu.start,
                &units[pu.start..end],
                pu.references,
                None,
            )?;
        }
        Ok(())
    }

    pub(in crate::access) fn coded<T>(
        &mut self,
        targets: &mut PictureTargets,
        start: usize,
        coded: CodedPicture<'_, T>,
    ) -> Result<(), Failure> {
        let config = coded.config();
        let refs = References::new(&config.sequence().prefix, &config.picture().prefix);
        self.observe(targets, start, coded.units(), refs, Some(&coded))
    }

    fn write(&mut self, nal: &VvcNalUnit, layer: u64) {
        if nal.must_discard() || !nal.header().nal_unit_type.is_parameter_set() {
            return;
        }
        let Ok(slot) = Slot::of(nal) else { return }; // reserved APS
        let tid = nal.header().temporal_id();
        if let Some(old) = self.slots.iter_mut().find(|s| s.slot == slot) {
            old.present |= layer;
            old.tid = tid;
            old.before_stsa = 0;
        } else {
            self.slots.push(Availability {
                slot,
                tid,
                present: layer,
                before_stsa: 0,
            });
        }
    }

    fn observe<T>(
        &mut self,
        targets: &mut PictureTargets,
        start: usize,
        units: &[(VvcNalUnit, T)],
        refs: References,
        coded: Option<&CodedPicture<'_, T>>,
    ) -> Result<(), Failure> {
        use VvcNaluType::{PhNut, RadlNut, RaslNut, StsaNut};
        let mut slices = units
            .iter()
            .enumerate()
            .filter(|(_, (n, _))| !n.must_discard() && n.header().nal_unit_type.is_vcl());
        let (first, (vcl, _)) = slices.next().expect("complete PU");
        let header = vcl.header();
        let id = header.nuh_layer_id;
        let layer = bit(id);
        let kind = header.nal_unit_type;
        let tid = header.temporal_id();
        let begins = targets.lighting.starts & layer != 0;
        if begins {
            self.known_start |= layer;
            self.claimed &= !layer;
            self.missing &= !layer;
            self.stale &= !layer;
            self.first_irap &= !layer;
            for s in &mut self.slots {
                s.present &= !layer;
                s.before_stsa &= !layer;
            }
        }
        if !refs.mixed && kind.is_irap() {
            if begins {
                self.first_irap |= layer;
            } else {
                self.first_irap &= !layer;
            }
        }
        if !refs.mixed && kind == StsaNut {
            for s in &mut self.slots {
                if tid == s.tid && matches!(s.slot, Slot::Pps(_) | Slot::Aps(..)) {
                    s.before_stsa |= layer;
                }
            }
        }
        // The PH (or its containing slice) references the VPS/SPS/PPS chain
        // (§§7.4.3.3–5). Only coded slices reference APSs (§7.4.3.6).
        let mut ph = first;
        for (i, (n, _)) in units[..first].iter().enumerate() {
            if !n.must_discard() && n.header().nal_unit_type == PhNut {
                ph = i;
            }
            self.write(n, layer);
        }
        // §3.118 also permits a mixture of RADL and RASL slices.
        let rasl = self.first_irap & layer != 0 && matches!(kind, RadlNut | RaslNut) && {
            let mut any = kind == RaslNut;
            slices.clone().all(|(_, (n, _))| {
                let k = n.header().nal_unit_type;
                any |= k == RaslNut;
                matches!(k, RadlNut | RaslNut)
            }) && any
        };
        let mut failed_at = None;
        let mut check = |slot, aps: Option<&VvcNalUnit>| {
            let occurrence = self.slots.iter().find(|s| s.slot == slot);
            let missing = !rasl
                && self.known_start & layer != 0
                && occurrence.is_none_or(|s| s.present & layer == 0);
            let stale = occurrence.is_some_and(|s| s.before_stsa & layer != 0 && s.tid == tid);
            if !(missing || stale) {
                return;
            }
            // No need to revisit slice references for available slots.
            // An unused APS can be stale without violating the guarantee.
            let index = if let Some(aps) = aps {
                match coded.and_then(|pic| pic.aps_reference_slice(aps)) {
                    None => return,
                    Some(0) => first,
                    Some(i) => slices.clone().nth(i - 1).expect("one VCL NAL per slice").0,
                }
            } else {
                ph
            };
            if missing {
                self.missing |= layer;
            }
            if stale {
                self.stale |= layer;
            }
            failed_at = Some(index.min(failed_at.unwrap_or(index)));
        };
        if refs.vps != 0 {
            check(Slot::Vps(refs.vps), None);
        }
        check(Slot::Sps(refs.sps), None);
        check(Slot::Pps(refs.pps), None);
        if let Some(picture) = coded {
            for aps in picture.config().aps() {
                check(Slot::of(aps).expect("active APS"), Some(aps));
            }
        }
        for (n, _) in &units[first + 1..] {
            self.write(n, layer);
        }
        let claim = targets.parameter_sets_inclusion(id, coded.is_none());
        let previously = self.claimed & layer != 0;
        if claim
            .update
            .is_some_and(|m| m.psii_self_contained_clvs_flag)
        {
            self.claimed |= layer;
        }
        if self.claimed & layer != 0 {
            if (self.missing | self.stale) & layer != 0 {
                let index = if previously {
                    start + failed_at.expect("new violation")
                } else {
                    claim.source.expect("local guarantee").0
                };
                let reason = if self.missing & layer != 0 {
                    "PSII referenced parameter set missing from CLVS"
                } else {
                    "PSII same-TID PPS or APS before STSA"
                };
                return Err((index, VvcCodecError::picture(reason)));
            }
            targets.self_contained |= layer;
        }
        Ok(())
    }
}
