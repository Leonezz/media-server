//! H.222.0 V9 §§2.6.130, 2.23.1 and 2.23.3. A PID carries complete
//! access units. Each prefix of the hierarchy is a separate representation.

use std::{fmt, sync::Arc};

use bytes::{Bytes, BytesMut};
use codec_vvc::{
    VvcAccessUnit, VvcAccessUnitAssembler, VvcConfig, VvcDci, VvcLayerId, VvcNaluType,
    VvcProfileTierLevel, VvcSyntax,
};
use mpeg2_formats::{HALF_MODULO_33, nonnegative_ticks_to_ns, signed_mod33_diff};
use mpegts_formats::{
    AdaptationField, Pcr, Pid, PmtStream, Timestamp33, TsPacket, VvcHdrWcg, VvcVideoDescriptor,
    VvcVideoProperties, psi::VvcTemporalPlan,
};
use wire_codec::{ByteWriter, WireEncode};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::MpegTsMuxConfig;
use crate::errors::{MpegTsAdapterError as Error, MpegTsAdapterResult as Result};

// The assembler at k sees exactly the NALs on PIDs 0..=k. It retains
// bounded parameter slots and sequence state, never an uncompleted AU.
// A transaction shares untouched branches, including during audio writes.
#[derive(Clone, Default)]
struct Representation {
    assembler: Arc<VvcAccessUnitAssembler>,
    next_cc: u8,
}

#[derive(Clone)]
pub(super) struct TemporalMux {
    plan: Arc<VvcTemporalPlan>,
    representations: Arc<[Representation]>,
    declarations: Arc<[PmtStream]>,
    layer: Option<VvcLayerId>,
    dci: Option<Arc<(Bytes, VvcDci)>>,
    last_dts: Option<(u64, Timestamp33)>,
}

impl fmt::Debug for TemporalMux {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TemporalMux")
            .field("plan", &self.plan)
            .field("layer", &self.layer)
            .field("last_dts", &self.last_dts)
            .finish_non_exhaustive()
    }
}

fn unsupported(pid: Pid, reason: &'static str) -> Error {
    Error::UnsupportedVvc {
        pid: pid.get(),
        reason,
    }
}

impl TemporalMux {
    pub(super) fn new(config: MpegTsMuxConfig, plan: VvcTemporalPlan) -> Result<Self> {
        if plan.base_pid() != config.video_pid {
            return Err(Error::InvalidConfig(
                "VVC temporal base PID must match video_pid",
            ));
        }
        if plan
            .ranges()
            .iter()
            .any(|(pid, _)| *pid == config.pmt_pid || *pid == config.audio_pid)
        {
            return Err(Error::InvalidConfig(
                "VVC temporal PIDs must not overlap PMT or audio PIDs",
            ));
        }
        Ok(Self {
            representations: vec![Representation::default(); plan.ranges().len()].into(),
            plan: Arc::new(plan),
            declarations: Arc::default(),
            layer: None,
            dci: None,
            last_dts: None,
        })
    }

    pub(super) fn start_segment(&mut self) {
        for member in Arc::make_mut(&mut self.representations) {
            member.assembler = Arc::default();
        }
    }

    pub(super) fn declarations(&self) -> &[PmtStream] {
        &self.declarations
    }

    fn highest_tid(&self) -> u8 {
        self.plan
            .ranges()
            .last()
            .expect("checked base PID")
            .1
            .temporal_id_max()
    }

    // The active SPS supplies the PTL for each independent OLS. If DCI
    // exists, signal one of its stream-wide PTLs, including its level.
    pub(super) fn configure(&mut self, config: &VvcConfig) -> Result<bool> {
        let pid = self.plan.base_pid();
        if !config.is_independent_layer()
            || self.layer.is_some_and(|layer| layer != config.layer_id())
        {
            return Err(unsupported(
                pid,
                "a VVC temporal plan requires one independent picture layer",
            ));
        }
        let sequence = config.sequence();
        if self.highest_tid() > sequence.prefix.sps_max_sublayers_minus1 {
            return Err(unsupported(pid, "VVC temporal plan exceeds the active SPS"));
        }
        let sps = sequence
            .prefix
            .profile_tier_level
            .as_deref()
            .ok_or_else(|| {
                unsupported(pid, "missing profile-tier-level for the VVC temporal plan")
            })?;
        let profile = if let Some(dci) = &self.dci {
            dci.1
                .profile_tier_levels
                .iter()
                .find(|ptl| {
                    ptl.general_profile_idc == sps.general_profile_idc
                        && (ptl.general_tier_flag || !sps.general_tier_flag)
                        && ptl.general_level_idc >= sps.general_level_idc
                        && !(ptl.ptl_frame_only_constraint_flag && sequence.sps_field_seq_flag)
                        && ptl
                            .general_sub_profile_idc
                            .iter()
                            .all(|id| sps.general_sub_profile_idc.contains(id))
                })
                .ok_or_else(|| unsupported(pid, "VVC DCI has no compatible profile-tier-level"))?
        } else {
            sps
        };
        let mut streams = Vec::with_capacity(self.plan.ranges().len());
        for &(pid, range) in self.plan.ranges() {
            let descriptor = descriptor(config, profile, range.temporal_id_max())?;
            streams.push(self.plan.pmt_stream(pid, descriptor)?);
        }
        self.layer = Some(config.layer_id());
        if streams == self.declarations.as_ref() {
            return Ok(false);
        }
        self.declarations = streams.into();
        Ok(true)
    }

    pub(super) fn select(&mut self, unit: &VvcAccessUnit) -> Result<(usize, Pid, bool)> {
        let base = self.plan.base_pid();
        let pid = self
            .plan
            .pid_for_temporal_id(unit.temporal_id())
            .ok_or_else(|| {
                unsupported(
                    base,
                    "VVC access unit is outside the planned temporal ranges",
                )
            })?;
        if self.highest_tid() > unit.operating_point().highest_tid() {
            return Err(unsupported(
                pid,
                "VVC temporal plan exceeds the selected operating point",
            ));
        }
        let index = self
            .plan
            .ranges()
            .iter()
            .position(|&(candidate, _)| candidate == pid)
            .expect("PID selected by this plan");
        let mut configure = self.declarations.is_empty();
        for (nal, ()) in unit.units() {
            if let VvcSyntax::Dci(dci) = nal.syntax() {
                if let Some(previous) = &self.dci {
                    if previous.0 != *nal.payload() {
                        return Err(unsupported(pid, "VVC DCI changed within a bitstream"));
                    }
                } else {
                    if nal.encoded_len() > VvcConfig::MAX_PARAMETER_BYTES {
                        return Err(unsupported(pid, "VVC DCI exceeds the parameter-set budget"));
                    }
                    self.dci = Some(Arc::new((
                        Bytes::copy_from_slice(nal.payload()),
                        dci.clone(),
                    )));
                    configure = true;
                }
            }
            // §2.23.1 requires every necessary VPS/SPS/PPS in the base ES.
            // A redundant copy of the already active PPS is harmless.
            if index != 0
                && matches!(
                    nal.header().nal_unit_type,
                    VvcNaluType::VpsNut | VvcNaluType::SpsNut | VvcNaluType::PpsNut
                )
                && nal != unit.config().pps()
            {
                return Err(unsupported(
                    pid,
                    "VVC subset cannot introduce a VPS, SPS or PPS",
                ));
            }
        }
        let changed = configure && self.configure(unit.config())?;
        Ok((index, pid, changed))
    }

    pub(super) fn check_representations(
        &mut self,
        index: usize,
        unit: &VvcAccessUnit,
    ) -> Result<()> {
        let pid = self.plan.ranges()[index].0;
        let highest_tid = self.highest_tid();
        for (member, &(target, _)) in Arc::make_mut(&mut self.representations)[index..]
            .iter_mut()
            .zip(&self.plan.ranges()[index..])
        {
            let assembler = Arc::make_mut(&mut member.assembler);
            for (nal, ()) in unit.units() {
                let prior =
                    assembler
                        .push(nal.clone(), ())
                        .ctx(Error::EncodeVideoAccessUnit, |e| {
                            frame!(
                                "mpegts.mux.vvc.temporal_nal",
                                pid = pid.get(),
                                target = target.get()
                            )
                            .with_reason(e.diagnostic())
                        })?;
                if prior.is_some() {
                    return Err(unsupported(
                        pid,
                        "VVC temporal PES contains more than one picture",
                    ));
                }
            }
            let bound = assembler
                .finish_access_unit()
                .ctx(Error::EncodeVideoAccessUnit, |e| {
                    frame!(
                        "mpegts.mux.vvc.temporal_au",
                        pid = pid.get(),
                        target = target.get()
                    )
                    .with_reason(e.diagnostic())
                })?
                .ok_or_else(|| unsupported(pid, "VVC temporal PES has no complete picture"))?;
            // An external OLS selection at the source need not be available
            // to a receiver that only sees the elementary streams.
            if bound.operating_point().highest_tid() < highest_tid {
                return Err(unsupported(
                    pid,
                    "in-band VVC operating point excludes a planned sublayer",
                ));
            }
            if !bound.config().same_base_sets(unit.config())
                || unit
                    .config()
                    .aps()
                    .iter()
                    .any(|set| unit.references_aps(set) && !bound.config().aps().contains(set))
            {
                return Err(unsupported(
                    pid,
                    "VVC representation depends on parameter sets from a higher PID",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn advance_clock(
        &mut self,
        index: usize,
        dts_ns: u64,
        pts_ns: u64,
        dts: Timestamp33,
        pts: Timestamp33,
    ) -> Result<()> {
        // §2.23.3 aggregates AUs in ascending DTS order. Test in the actual
        // PES timebase, where distinct nanosecond instants can coincide.
        let pid = self.plan.ranges()[index].0;
        let half =
            nonnegative_ticks_to_ns(HALF_MODULO_33).expect("33-bit timestamp fits nanoseconds");
        if let Some((last, last_ticks)) = self.last_dts
            && (dts_ns <= last
                || dts_ns - last > half
                || signed_mod33_diff(dts.get(), last_ticks.get()) <= 0)
        {
            return Err(unsupported(
                pid,
                "VVC temporal DTS must advance unambiguously at 90 kHz",
            ));
        }
        if pts_ns.abs_diff(dts_ns) > half
            || signed_mod33_diff(pts.get(), dts.get()) == -HALF_MODULO_33
        {
            return Err(unsupported(
                pid,
                "ambiguous VVC temporal presentation timestamp",
            ));
        }
        self.last_dts = Some((dts_ns, dts));
        Ok(())
    }

    pub(super) fn destination(&mut self, index: usize) -> (Pid, &mut u8) {
        (
            self.plan.ranges()[index].0,
            &mut Arc::make_mut(&mut self.representations)[index].next_cc,
        )
    }

    // H.222.0 §2.4.3.3. No payload, no continuity increment. The base
    // has already emitted at least one PES before a subset is admitted.
    pub(super) fn emit_base_pcr(&self, pcr: Pcr, out: &mut BytesMut) -> Result<()> {
        let af = AdaptationField {
            pcr: Some(pcr),
            ..Default::default()
        };
        let cc = self.representations[0].next_cc.wrapping_sub(1);
        let (packet, _) = TsPacket::pack_payload(self.plan.base_pid(), false, cc, Some(af), &[])?;
        packet.encode(&mut ByteWriter::new(out))?;
        Ok(())
    }
}

fn descriptor(
    config: &VvcConfig,
    profile: &VvcProfileTierLevel,
    highest_tid: u8,
) -> Result<VvcVideoDescriptor> {
    let vui = config.sequence().vui.as_ref();
    // H.266 §7.4.4.1 infers an absent sublayer level from the next
    // higher layer, terminating at general_level_idc. A DCI PTL has no
    // sublayer entries, so its stream-wide level is retained verbatim.
    let level_idc = profile
        .sublayer_level_idc
        .iter()
        .skip(usize::from(highest_tid))
        .flatten()
        .next()
        .copied()
        .unwrap_or(profile.general_level_idc);
    Ok(VvcVideoDescriptor {
        profile_idc: profile.general_profile_idc,
        tier_flag: profile.general_tier_flag,
        sub_profile_idc: profile.general_sub_profile_idc.clone(),
        progressive_source_flag: vui.is_some_and(|v| v.vui_progressive_source_flag),
        interlaced_source_flag: vui.is_some_and(|v| v.vui_interlaced_source_flag),
        non_packed_constraint_flag: vui.is_some_and(|v| v.vui_non_packed_constraint_flag),
        frame_only_constraint_flag: profile.ptl_frame_only_constraint_flag,
        level_idc,
        vvc_still_present_flag: true,
        vvc_24hr_picture_present_flag: false,
        video_properties: VvcVideoProperties::try_new(VvcHdrWcg::NoIndication, 0)?,
        temporal_range: None,
    })
}
