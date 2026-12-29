//! H.266 V4 §§7.3.5 and 7.4.6. These are signalled clock and CPB
//! parameters, independent of transport timestamps and HRD simulation.
use super::{config::allocation, ue_max};
use crate::{VvcCodecError, VvcCodecResult, params::bounded_ue};
use wire_codec::{BitCursor, FieldSpec, WireSchema};

const MAX_CPB_COUNT: u8 = 32;
const MAX_DURATION_MINUS1: u32 = 2047;
const MAX_CPB_VALUE_MINUS1: u32 = u32::MAX - 1;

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
        let first = if all == Some(true) { 0 } else { max_tid };
        let sublayers = b.scope(f.ols_timing_hrd_parameters, |b| {
            (first..=max_tid)
                .map(|id| {
                    b.scope_indexed(VvcHrdSublayer::SCHEMA.root, u32::from(id), |b| {
                        VvcHrdSublayer::decode(b, &general, count)
                    })
                })
                .collect::<VvcCodecResult<Vec<_>>>()
        })?;
        if count == 0
            && !sublayers
                .iter()
                .any(|s| s.elemental_duration_in_tc_minus1.is_some())
        {
            return Err(VvcCodecError::picture(
                "timing without HRD has no fixed-rate sublayer",
            ));
        }
        Ok(Self {
            general,
            sps_sublayer_cpb_params_present_flag: all,
            sublayers,
        })
    }

    pub(super) fn retained_heap_bytes(&self) -> usize {
        allocation(&self.sublayers)
            + self
                .sublayers
                .iter()
                .map(|s| allocation(&s.nal_schedules) + allocation(&s.vcl_schedules))
                .sum::<usize>()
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
    fn decode(b: &mut impl BitCursor) -> VvcCodecResult<(Self, u8)> {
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
