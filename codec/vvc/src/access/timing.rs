//! H.266 V4 §§7.3.5 and 7.4.6. These are signalled clock and CPB
//! parameters, independent of transport timestamps and HRD simulation.
use super::{VvcSequenceHeader, config::allocation, ue_max};
use crate::{VvcCodecError, VvcCodecResult, params::bounded_ue};
use wire_codec::{BitCursor, FieldSpec, WireSchema};

pub(super) mod removal;
pub use removal::{VvcHrdClock, VvcHrdTime};

const MAX_CPB_COUNT: u8 = 32;
const MAX_DURATION_MINUS1: u32 = 2047;
const MAX_CPB_VALUE_MINUS1: u32 = u32::MAX - 1;

/// AU-level NAL HRD parameters for one temporal representation. No
/// relationship between DTS spacing and the nominal frame rate is assumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VvcNalHrdLimits {
    bit_rate: u64,
    cpb_size_bits: u64,
    max_bit_rate: u64,
}

impl VvcNalHrdLimits {
    pub(crate) fn from_profile(max_bit_rate: u64, cpb_size_bits: u64) -> Self {
        Self {
            bit_rate: max_bit_rate,
            cpb_size_bits,
            max_bit_rate,
        }
    }

    /// BitRate[Htid][SchedSelIdx] in bits/s.
    pub fn bit_rate(self) -> u64 {
        self.bit_rate
    }

    pub fn cpb_size_bits(self) -> u64 {
        self.cpb_size_bits
    }

    /// BrNalFactor × MaxBR in bits/s, independent of the CPB schedule.
    pub fn max_bit_rate(self) -> u64 {
        self.max_bit_rate
    }
}

impl VvcSequenceHeader {
    /// H.266 §7.4.6.2 (108) and C.1 (1596). One tick is num_units_in_tick / time_scale seconds.
    pub(super) fn output_interval(&self, htid: u8, periods: u16) -> Option<(u64, u32)> {
        let hrd = self.timing_hrd.as_ref()?;
        let row =
            VvcHrdSublayer::for_tid(&hrd.sublayers, self.prefix.sps_max_sublayers_minus1, htid)?;
        let ticks = u64::from(row.elemental_duration_in_tc_minus1?) + 1;
        Some((
            u64::from(periods) * ticks * u64::from(hrd.general.num_units_in_tick),
            hrd.general.time_scale,
        ))
    }

    /// H.266 V4 §§7.4.3.3, 7.4.6.3, equations (109)–(110). Single-layer
    /// OLSs use the SPS, even in a multilayer VPS. Select the lowest-rate
    /// conforming AU schedule, keeping its paired size. With no NAL HRD
    /// schedule, the applicable sublayer PTL supplies both limits.
    pub fn nal_hrd_limits(&self, tid: u8) -> VvcCodecResult<VvcNalHrdLimits> {
        if tid > self.prefix.sps_max_sublayers_minus1 {
            return Err(VvcCodecError::picture("HRD sublayer exceeds SPS"));
        }
        let limits = self
            .prefix
            .profile_tier_level
            .as_ref()
            .ok_or_else(|| VvcCodecError::picture("missing single-layer HRD profile"))?
            .nal_hrd_limits(tid)?;
        let Some(hrd) = self
            .timing_hrd
            .as_ref()
            .filter(|h| h.general.general_nal_hrd_params_present_flag)
        else {
            return Ok(limits);
        };
        let max_tid = self.prefix.sps_max_sublayers_minus1;
        let explicit = hrd.sps_sublayer_cpb_params_present_flag;
        let layer = VvcHrdSublayer::for_tid(&hrd.sublayers, max_tid, tid)
            .filter(|_| explicit == (max_tid > 0).then_some(hrd.sublayers.len() > 1))
            .ok_or_else(|| VvcCodecError::picture("inconsistent NAL HRD sublayers"))?;
        for schedule in &layer.nal_schedules {
            let (bit_rate, cpb_size_bits) = schedule
                .au_limits(&hrd.general)
                .ok_or_else(|| VvcCodecError::picture("invalid NAL HRD scales"))?;
            if bit_rate <= limits.max_bit_rate && cpb_size_bits <= limits.cpb_size_bits {
                return Ok(VvcNalHrdLimits {
                    bit_rate,
                    cpb_size_bits,
                    ..limits
                });
            }
        }
        Err(VvcCodecError::picture("no conforming NAL HRD schedule"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sps_timing_hrd", spec = media_standards::H266_V4, syntax = "7.3.2.4", semantics = "7.4.3.4")]
#[wire_scope(
    ols_timing_hrd_parameters,
    doc = "Output layer set timing and HRD parameters.",
    syntax = "7.3.5.2",
    semantics = "7.4.6.2"
)]
pub struct VvcTimingHrd {
    #[wire(skip)]
    pub general: VvcGeneralTimingHrd,
    /// Explicit schedules for every temporal sublayer when set.
    #[wire(domain = Flag)]
    pub sps_sublayer_cpb_params_present_flag: Option<bool>,
    /// Explicitly coded sublayers, from the lowest signalled TID to the highest.
    #[wire(skip)]
    pub sublayers: Vec<VvcHrdSublayer>,
}

impl VvcTimingHrd {
    pub(super) fn decode(b: &mut impl BitCursor, max_tid: u8) -> VvcCodecResult<Self> {
        let f = &Self::F;
        let (general, count) = b.scope(
            VvcGeneralTimingHrd::SCHEMA.root,
            VvcGeneralTimingHrd::decode,
        )?;
        let all = (max_tid > 0)
            .then(|| b.bit(f.sps_sublayer_cpb_params_present_flag))
            .transpose()?;
        let sublayers = b.scope(f.ols_timing_hrd_parameters, |b| {
            VvcHrdSublayer::decode_ols(b, &general, count, max_tid, all == Some(true))
        })?;
        Ok(Self {
            general,
            sps_sublayer_cpb_params_present_flag: all,
            sublayers,
        })
    }

    pub(super) fn retained_heap_bytes(&self) -> usize {
        VvcHrdSublayer::retained_bytes(&self.sublayers)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "general_timing_hrd_parameters", spec = media_standards::H266_V4, syntax = "7.3.5.1", semantics = "7.4.6.1")]
#[wire_transient(
    general_du_hrd_params_present_flag,
    domain = Flag,
    doc = "Decoding unit timing fields follow."
)]
#[wire_transient(
    hrd_cpb_cnt_minus1,
    domain = Numeric,
    doc = "Number of schedules minus one in each present HRD table."
)]
pub struct VvcGeneralTimingHrd {
    /// Number of clock units per tick.
    #[wire(domain = Numeric)]
    pub num_units_in_tick: u32,
    /// Number of clock units per second.
    #[wire(domain = Numeric)]
    pub time_scale: u32,
    /// NAL HRD parameters for the Type II conformance point are present.
    #[wire(domain = Flag)]
    pub general_nal_hrd_params_present_flag: bool,
    /// VCL HRD parameters for the Type I conformance point are present.
    #[wire(domain = Flag)]
    pub general_vcl_hrd_params_present_flag: bool,
    /// Require common picture timing across output layer sets and forbid scalable-nested picture timing SEI when set.
    #[wire(domain = Flag)]
    pub general_same_pic_timing_in_all_ols_flag: Option<bool>,
    /// Subdivision of a tick into sub-ticks, minus two.
    #[wire(domain = Numeric)]
    pub tick_divisor_minus2: Option<u8>,
    /// Bit-rate scale exponent.
    #[wire(domain = Numeric)]
    pub bit_rate_scale: Option<u8>,
    /// AU-level CPB size scale exponent.
    #[wire(domain = Numeric)]
    pub cpb_size_scale: Option<u8>,
    /// Decoding-unit-level CPB size scale exponent.
    #[wire(domain = Numeric)]
    pub cpb_size_du_scale: Option<u8>,
}

impl VvcGeneralTimingHrd {
    pub(super) fn decode(b: &mut impl BitCursor) -> VvcCodecResult<(Self, u8)> {
        let f = &Self::F;
        let mut clock = |field| {
            b.try_map_bits(field, 32, |v| {
                if v == 0 {
                    Err(VvcCodecError::invalid(field, v))
                } else {
                    Ok(v as u32)
                }
            })
        };
        let num_units_in_tick = clock(f.num_units_in_tick)?;
        let time_scale = clock(f.time_scale)?;
        let nal = b.bit(f.general_nal_hrd_params_present_flag)?;
        let vcl = b.bit(f.general_vcl_hrd_params_present_flag)?;
        let same = (nal || vcl)
            .then(|| b.bit(f.general_same_pic_timing_in_all_ols_flag))
            .transpose()?;
        let du = (nal || vcl) && b.bit(f.general_du_hrd_params_present_flag)?;
        let tick_divisor_minus2 = du
            .then(|| b.u8_bits(f.tick_divisor_minus2, 8))
            .transpose()?;
        let bit_rate_scale = (nal || vcl)
            .then(|| b.u8_bits(f.bit_rate_scale, 4))
            .transpose()?;
        let cpb_size_scale = (nal || vcl)
            .then(|| b.u8_bits(f.cpb_size_scale, 4))
            .transpose()?;
        let cpb_size_du_scale = du.then(|| b.u8_bits(f.cpb_size_du_scale, 4)).transpose()?;
        let count = if nal || vcl {
            bounded_ue(b, f.hrd_cpb_cnt_minus1, MAX_CPB_COUNT - 1)? + 1
        } else {
            0
        };
        Ok((
            Self {
                num_units_in_tick,
                time_scale,
                general_nal_hrd_params_present_flag: nal,
                general_vcl_hrd_params_present_flag: vcl,
                general_same_pic_timing_in_all_ols_flag: same,
                tick_divisor_minus2,
                bit_rate_scale,
                cpb_size_scale,
                cpb_size_du_scale,
            },
            count,
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sublayer", spec = media_standards::H266_V4, syntax = "7.3.5.2", semantics = "7.4.6.2")]
#[wire_scope(nal_hrd, doc = "NAL HRD schedules.")]
#[wire_scope(vcl_hrd, doc = "VCL HRD schedules.")]
pub struct VvcHrdSublayer {
    /// Impose a fixed output rate when set, otherwise read fixed_pic_rate_within_cvs_flag.
    #[wire(domain = Flag)]
    pub fixed_pic_rate_general_flag: bool,
    /// Constrain the output rate within a coded video sequence when set. A clear flag leaves it unconstrained.
    #[wire(domain = Flag)]
    pub fixed_pic_rate_within_cvs_flag: Option<bool>,
    /// Clock ticks per elemental output interval minus one.
    #[wire(domain = Numeric)]
    pub elemental_duration_in_tc_minus1: Option<u16>,
    /// Allow delayed removal for low-delay operation.
    #[wire(domain = Flag)]
    pub low_delay_hrd_flag: Option<bool>,
    #[wire(skip)]
    pub nal_schedules: Vec<VvcCpbSchedule>,
    #[wire(skip)]
    pub vcl_schedules: Vec<VvcCpbSchedule>,
}

impl VvcHrdSublayer {
    pub(super) fn schedule_count(&self) -> usize {
        self.nal_schedules.len().max(self.vcl_schedules.len())
    }

    pub(super) fn retained_bytes(rows: &Vec<Self>) -> usize {
        allocation(rows)
            + rows
                .iter()
                .map(|s| allocation(&s.nal_schedules) + allocation(&s.vcl_schedules))
                .sum::<usize>()
    }

    // §7.4.6.3. A single highest row also applies to all lower sublayers.
    pub(super) fn for_tid(rows: &[Self], highest: u8, tid: u8) -> Option<&Self> {
        if tid > highest {
            return None;
        }
        match rows {
            [row] => Some(row),
            rows if rows.len() == usize::from(highest) + 1 => rows.get(usize::from(tid)),
            _ => None,
        }
    }

    pub(super) fn decode_ols(
        b: &mut impl BitCursor,
        general: &VvcGeneralTimingHrd,
        count: u8,
        max_tid: u8,
        all: bool,
    ) -> VvcCodecResult<Vec<Self>> {
        let first = if all { 0 } else { max_tid };
        let sublayers = (first..=max_tid)
            .map(|id| {
                b.scope_indexed(Self::SCHEMA.root, u32::from(id), |b| {
                    Self::decode(b, general, count)
                })
            })
            .collect::<VvcCodecResult<Vec<_>>>()?;
        if count == 0
            && !sublayers
                .iter()
                .any(|s| s.elemental_duration_in_tc_minus1.is_some())
        {
            return Err(VvcCodecError::picture(
                "timing without HRD has no fixed-rate sublayer",
            ));
        }
        Ok(sublayers)
    }

    fn decode(
        b: &mut impl BitCursor,
        general: &VvcGeneralTimingHrd,
        count: u8,
    ) -> VvcCodecResult<Self> {
        let f = &Self::F;
        let fixed = b.bit(f.fixed_pic_rate_general_flag)?;
        let within = (!fixed)
            .then(|| b.bit(f.fixed_pic_rate_within_cvs_flag))
            .transpose()?;
        let duration = within
            .unwrap_or(true)
            .then(|| ue_max(b, f.elemental_duration_in_tc_minus1, MAX_DURATION_MINUS1))
            .transpose()?;
        let low_delay_hrd_flag = (duration.is_none() && count == 1)
            .then(|| b.bit(f.low_delay_hrd_flag))
            .transpose()?;
        let mut schedules = |scope, present| {
            if present {
                b.scope(scope, |b| {
                    VvcCpbSchedule::decode(b, count, general.tick_divisor_minus2.is_some())
                })
            } else {
                Ok(Vec::new())
            }
        };
        Ok(Self {
            fixed_pic_rate_general_flag: fixed,
            fixed_pic_rate_within_cvs_flag: within,
            elemental_duration_in_tc_minus1: duration.map(|n| n as u16),
            low_delay_hrd_flag,
            nal_schedules: schedules(f.nal_hrd, general.general_nal_hrd_params_present_flag)?,
            vcl_schedules: schedules(f.vcl_hrd, general.general_vcl_hrd_params_present_flag)?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "cpb", spec = media_standards::H266_V4, syntax = "7.3.5.3", semantics = "7.4.6.3")]
pub struct VvcCpbSchedule {
    /// Input bit rate mantissa minus one at the AU level.
    #[wire(domain = Numeric)]
    pub bit_rate_value_minus1: u32,
    /// Coded picture buffer size mantissa minus one at the AU level.
    #[wire(domain = Numeric)]
    pub cpb_size_value_minus1: u32,
    /// Buffer size mantissa minus one at the decoding unit level.
    #[wire(domain = Numeric)]
    pub cpb_size_du_value_minus1: Option<u32>,
    /// Input bit rate mantissa minus one at the decoding unit level.
    #[wire(domain = Numeric)]
    pub bit_rate_du_value_minus1: Option<u32>,
    /// The schedule uses a constant bit rate when set and an intermittent bit rate when clear.
    #[wire(domain = Flag)]
    pub cbr_flag: bool,
}

// §7.4.6.3 requires increasing rates and non-increasing sizes.
fn increasing_rate(
    b: &mut impl BitCursor,
    field: FieldSpec,
    previous: Option<u32>,
) -> VvcCodecResult<u32> {
    b.try_map_ue(field, |n| {
        if n > u64::from(MAX_CPB_VALUE_MINUS1) || previous.is_some_and(|v| n <= u64::from(v)) {
            Err(VvcCodecError::invalid(field, n))
        } else {
            Ok(n as u32)
        }
    })
}

impl VvcCpbSchedule {
    // §7.4.6.3 (109)–(112). Keep BitRate and CpbSize on the same
    // schedule. The AU and DU bit rates share one scale, the sizes do not.
    fn limits(
        hrd: &VvcGeneralTimingHrd,
        rate: u32,
        size: u32,
        size_scale: Option<u8>,
    ) -> Option<(u64, u64)> {
        let (Some(rate_scale @ 0..=15), Some(size_scale @ 0..=15)) =
            (hrd.bit_rate_scale, size_scale)
        else {
            return None;
        };
        Some((
            (u64::from(rate) + 1) << (6 + rate_scale),
            (u64::from(size) + 1) << (4 + size_scale),
        ))
    }

    pub(super) fn au_limits(&self, hrd: &VvcGeneralTimingHrd) -> Option<(u64, u64)> {
        Self::limits(
            hrd,
            self.bit_rate_value_minus1,
            self.cpb_size_value_minus1,
            hrd.cpb_size_scale,
        )
    }

    pub(super) fn du_limits(&self, hrd: &VvcGeneralTimingHrd) -> Option<(u64, u64)> {
        Self::limits(
            hrd,
            self.bit_rate_du_value_minus1?,
            self.cpb_size_du_value_minus1?,
            hrd.cpb_size_du_scale,
        )
    }

    fn decode(b: &mut impl BitCursor, count: u8, du: bool) -> VvcCodecResult<Vec<Self>> {
        let f = &Self::F;
        let mut schedules: Vec<Self> = Vec::with_capacity(usize::from(count));
        for index in 0..count {
            let prev = schedules.last();
            let item = b.scope_indexed(Self::SCHEMA.root, u32::from(index), |b| {
                let bit_rate_value_minus1 = increasing_rate(
                    b,
                    f.bit_rate_value_minus1,
                    prev.map(|p| p.bit_rate_value_minus1),
                )?;
                let cpb_size_value_minus1 = ue_max(
                    b,
                    f.cpb_size_value_minus1,
                    prev.map_or(MAX_CPB_VALUE_MINUS1, |p| p.cpb_size_value_minus1),
                )?;
                let cpb_size_du_value_minus1 = du
                    .then(|| {
                        ue_max(
                            b,
                            f.cpb_size_du_value_minus1,
                            prev.and_then(|p| p.cpb_size_du_value_minus1)
                                .unwrap_or(MAX_CPB_VALUE_MINUS1),
                        )
                    })
                    .transpose()?;
                let bit_rate_du_value_minus1 = du
                    .then(|| {
                        increasing_rate(
                            b,
                            f.bit_rate_du_value_minus1,
                            prev.and_then(|p| p.bit_rate_du_value_minus1),
                        )
                    })
                    .transpose()?;
                Ok::<_, VvcCodecError>(Self {
                    bit_rate_value_minus1,
                    cpb_size_value_minus1,
                    cpb_size_du_value_minus1,
                    bit_rate_du_value_minus1,
                    cbr_flag: b.bit(f.cbr_flag)?,
                })
            })?;
            schedules.push(item);
        }
        Ok(schedules)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{VvcAnnexB, VvcNaluType};
    use wire_codec::{WireDecode, WireInspect};

    fn sequence() -> VvcSequenceHeader {
        let annex =
            VvcAnnexB::decode_exact(&include_bytes!("../../tests/vvenc-b.vvc")[..]).unwrap();
        let sps = annex
            .units()
            .iter()
            .find(|n| n.nal.header().nal_unit_type == VvcNaluType::SpsNut)
            .unwrap();
        VvcSequenceHeader::inspect_bytes(sps.nal.payload().clone())
            .parsed
            .unwrap()
    }

    #[test]
    fn fixed_frame_intervals_use_the_selected_sublayer_and_repetition_count() {
        let mut sps = sequence();
        let hrd = sps.timing_hrd.as_mut().unwrap();
        hrd.general.num_units_in_tick = 1001;
        hrd.general.time_scale = 60_000;
        hrd.sublayers.truncate(1);
        hrd.sublayers[0].elemental_duration_in_tc_minus1 = Some(1);
        assert_eq!(sps.output_interval(0, 3), Some((6006, 60_000)));
        assert_eq!(sps.output_interval(5, 1), Some((2002, 60_000)));
        assert_eq!(sps.output_interval(6, 1), None);

        let hrd = sps.timing_hrd.as_mut().unwrap();
        hrd.sps_sublayer_cpb_params_present_flag = Some(true);
        hrd.sublayers.resize(6, hrd.sublayers[0].clone());
        hrd.sublayers[0].elemental_duration_in_tc_minus1 = Some(3);
        hrd.sublayers[5].elemental_duration_in_tc_minus1 = None;
        assert_eq!(sps.output_interval(0, 1), Some((4004, 60_000)));
        assert_eq!(sps.output_interval(5, 1), None);
        sps.timing_hrd = None;
        assert_eq!(sps.output_interval(0, 1), None);
    }

    #[test]
    fn hrd_uses_the_inferred_sublayer_level_and_distinct_rate_and_cpb_factors() {
        let mut sps = sequence();
        assert!(sps.nal_hrd_limits(6).is_err());
        let base = sps.nal_hrd_limits(0).unwrap();
        assert_eq!(base.bit_rate(), 140_800);
        assert_eq!(base.cpb_size_bits(), 385_000);
        let profile = sps.prefix.profile_tier_level.as_mut().unwrap();
        profile.sublayer_level_idc[2] = Some(96);
        profile.general_level_idc = 102;
        let lower = profile.nal_hrd_limits(0).unwrap();
        assert_eq!(lower.bit_rate(), 66_000_000);
        assert_eq!(lower.cpb_size_bits(), 88_000_000);
        let upper = profile.nal_hrd_limits(3).unwrap();
        assert_eq!(upper.bit_rate(), 264_000_000);
        assert_eq!(upper.cpb_size_bits(), 198_000_000);
        profile.general_tier_flag = true;
        profile.general_profile_idc = 2;
        let high = profile.nal_hrd_limits(5).unwrap();
        assert_eq!(high.bit_rate(), 2_112_000_000);
        assert_eq!(high.cpb_size_bits(), 1_056_000_000);
        for (id, level) in [(1, 51), (1, 255), (65, 64), (127, 64)] {
            profile.general_profile_idc = id;
            profile.general_level_idc = level;
            assert!(profile.nal_hrd_limits(5).is_err());
        }
    }

    #[test]
    fn explicit_nal_hrd_keeps_rate_and_size_on_the_same_au_schedule() {
        let mut sps = sequence();
        let timing = sps.timing_hrd.as_mut().unwrap();
        timing.general.general_nal_hrd_params_present_flag = true;
        timing.general.bit_rate_scale = Some(2);
        timing.general.cpb_size_scale = Some(3);
        let schedule = |rate, size| VvcCpbSchedule {
            bit_rate_value_minus1: rate,
            cpb_size_value_minus1: size,
            cpb_size_du_value_minus1: None,
            bit_rate_du_value_minus1: None,
            cbr_flag: false,
        };
        // Schedule 0 exceeds MaxCPB, schedule 2 exceeds MaxBR.
        timing.sublayers[0].nal_schedules = vec![
            schedule(399, 4_000),
            schedule(499, 2_999),
            schedule(600, 2_000),
        ];
        for tid in [0, 5] {
            let limits = sps.nal_hrd_limits(tid).unwrap();
            assert_eq!(limits.bit_rate(), 128_000);
            assert_eq!(limits.cpb_size_bits(), 384_000);
            assert_eq!(limits.max_bit_rate(), 140_800);
        }
        let timing = sps.timing_hrd.as_mut().unwrap();
        timing.sps_sublayer_cpb_params_present_flag = Some(true);
        timing.sublayers.resize(6, timing.sublayers[0].clone());
        timing.sublayers[0].nal_schedules = vec![schedule(249, 999)];
        timing.sublayers[1].nal_schedules.remove(1);
        assert_eq!(sps.nal_hrd_limits(0).unwrap().bit_rate(), 64_000);
        assert!(sps.nal_hrd_limits(1).is_err());
        assert_eq!(sps.nal_hrd_limits(5).unwrap().bit_rate(), 128_000);
        sps.timing_hrd.as_mut().unwrap().sublayers.pop();
        assert!(sps.nal_hrd_limits(5).is_err());
    }
}
