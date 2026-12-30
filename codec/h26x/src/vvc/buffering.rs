//! H.266 V4 D.3.1–D.3.2. Every length in buffering_period() is
//! self-contained. Matching an HRD schedule and the history of earlier
//! buffering periods requires the actual operation point.

use super::buffer_bytes;
use wire_codec::{BitCursor, FieldSpec, WireCodecError, WireCodecResult, WireSchema};

pub(super) const MAX_DELTAS: u64 = 16;
pub(super) const MAX_SCHEDULES: u64 = 32;

/// Present only when the BP carries decoding-unit HRD parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "du_hrd", spec = media_standards::H266_V4, syntax = "Annex D.3.1", semantics = "Annex D.3.2")]
pub struct VvcDuHrd {
    /// Width of a DU CPB removal delay increment minus one.
    #[wire(domain = Numeric)]
    pub bp_du_cpb_removal_delay_increment_length_minus1: u8,
    /// Width of a DU DPB output delay minus one.
    #[wire(domain = Numeric)]
    pub bp_dpb_output_delay_du_length_minus1: u8,
    /// PT carries the DU CPB timing fields.
    #[wire(domain = Flag)]
    pub bp_du_cpb_params_in_pic_timing_sei_flag: bool,
    /// PT carries the DU DPB timing fields.
    #[wire(domain = Flag)]
    pub bp_du_dpb_params_in_pic_timing_sei_flag: bool,
}

impl VvcDuHrd {
    fn decode(c: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            bp_du_cpb_removal_delay_increment_length_minus1: c
                .u8_bits(f.bp_du_cpb_removal_delay_increment_length_minus1, 5)?,
            bp_dpb_output_delay_du_length_minus1: c
                .u8_bits(f.bp_dpb_output_delay_du_length_minus1, 5)?,
            bp_du_cpb_params_in_pic_timing_sei_flag: c
                .bit(f.bp_du_cpb_params_in_pic_timing_sei_flag)?,
            bp_du_dpb_params_in_pic_timing_sei_flag: c
                .bit(f.bp_du_dpb_params_in_pic_timing_sei_flag)?,
        })
    }
}

/// Signalled initial values for one sublayer and schedule index. The NAL
/// and VCL tables use the same indices but are read in distinct loops.
/// Missing values remain absent until the applicable HRD is known.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, WireSchema)]
#[wire(name = "initial_cpb", spec = media_standards::H266_V4, syntax = "Annex D.3.1", semantics = "Annex D.3.2")]
#[wire_scope(nal, doc = "NAL HRD schedule at this index.")]
#[wire_scope(vcl, doc = "VCL HRD schedule at this index.")]
pub struct VvcInitialCpb {
    /// Initial CPB removal delay for the NAL schedule.
    #[wire(domain = Numeric, unit = "90 kHz ticks")]
    pub bp_nal_initial_cpb_removal_delay: Option<u32>,
    /// Initial CPB removal offset for the NAL schedule.
    #[wire(domain = Numeric, unit = "90 kHz ticks")]
    pub bp_nal_initial_cpb_removal_offset: Option<u32>,
    /// Alternative initial delay for the NAL schedule.
    #[wire(domain = Numeric, unit = "90 kHz ticks")]
    pub bp_nal_initial_alt_cpb_removal_delay: Option<u32>,
    /// Alternative initial offset for the NAL schedule.
    #[wire(domain = Numeric, unit = "90 kHz ticks")]
    pub bp_nal_initial_alt_cpb_removal_offset: Option<u32>,
    /// Initial CPB removal delay for the VCL schedule.
    #[wire(domain = Numeric, unit = "90 kHz ticks")]
    pub bp_vcl_initial_cpb_removal_delay: Option<u32>,
    /// Initial CPB removal offset for the VCL schedule.
    #[wire(domain = Numeric, unit = "90 kHz ticks")]
    pub bp_vcl_initial_cpb_removal_offset: Option<u32>,
    /// Alternative initial delay for the VCL schedule.
    #[wire(domain = Numeric, unit = "90 kHz ticks")]
    pub bp_vcl_initial_alt_cpb_removal_delay: Option<u32>,
    /// Alternative initial offset for the VCL schedule.
    #[wire(domain = Numeric, unit = "90 kHz ticks")]
    pub bp_vcl_initial_alt_cpb_removal_offset: Option<u32>,
}

fn delay(c: &mut impl BitCursor, field: FieldSpec, width: u32) -> WireCodecResult<u32> {
    c.try_map_bits(field, width, |v| {
        (v != 0)
            .then_some(v as u32)
            .ok_or(WireCodecError::InvalidData(
                "zero VVC initial CPB removal delay",
            ))
    })
}

impl VvcInitialCpb {
    fn sublayer(
        c: &mut impl BitCursor,
        count: usize,
        width: u32,
        nal: bool,
        vcl: bool,
        du: bool,
    ) -> WireCodecResult<Vec<Self>> {
        let f = Self::F;
        // The checked count is at most 32, even for a clipped payload.
        let mut entries = vec![Self::default(); count];
        if nal {
            for (j, e) in entries.iter_mut().enumerate() {
                c.scope_indexed(f.nal, j as u32, |c| {
                    e.bp_nal_initial_cpb_removal_delay =
                        Some(delay(c, f.bp_nal_initial_cpb_removal_delay, width)?);
                    e.bp_nal_initial_cpb_removal_offset =
                        Some(c.u32_bits(f.bp_nal_initial_cpb_removal_offset, width)?);
                    if du {
                        e.bp_nal_initial_alt_cpb_removal_delay =
                            Some(delay(c, f.bp_nal_initial_alt_cpb_removal_delay, width)?);
                        e.bp_nal_initial_alt_cpb_removal_offset =
                            Some(c.u32_bits(f.bp_nal_initial_alt_cpb_removal_offset, width)?);
                    }
                    Ok::<_, WireCodecError>(())
                })?;
            }
        }
        if vcl {
            for (j, e) in entries.iter_mut().enumerate() {
                c.scope_indexed(f.vcl, j as u32, |c| {
                    e.bp_vcl_initial_cpb_removal_delay =
                        Some(delay(c, f.bp_vcl_initial_cpb_removal_delay, width)?);
                    e.bp_vcl_initial_cpb_removal_offset =
                        Some(c.u32_bits(f.bp_vcl_initial_cpb_removal_offset, width)?);
                    if du {
                        e.bp_vcl_initial_alt_cpb_removal_delay =
                            Some(delay(c, f.bp_vcl_initial_alt_cpb_removal_delay, width)?);
                        e.bp_vcl_initial_alt_cpb_removal_offset =
                            Some(c.u32_bits(f.bp_vcl_initial_alt_cpb_removal_offset, width)?);
                    }
                    Ok::<_, WireCodecError>(())
                })?;
            }
        }
        Ok(entries)
    }
}

/// Self-contained syntax of one buffering period. Counts and presence
/// flags are represented by the corresponding vectors and options.
#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "buffering_period", spec = media_standards::H266_V4, syntax = "Annex D.3.1", semantics = "Annex D.3.2")]
#[wire_transient(
    bp_nal_hrd_params_present_flag,
    domain = Flag,
    doc = "NAL HRD initial delays and offsets are present."
)]
#[wire_transient(
    bp_vcl_hrd_params_present_flag,
    domain = Flag,
    doc = "VCL HRD initial delays and offsets are present."
)]
#[wire_transient(
    bp_du_hrd_params_present_flag,
    domain = Flag,
    doc = "DU parameters and alternative initial CPB pairs follow."
)]
#[wire_transient(
    bp_additional_concatenation_info_present_flag,
    domain = Flag,
    doc = "A concatenation delay bound follows."
)]
#[wire_transient(
    bp_cpb_removal_delay_deltas_present_flag,
    domain = Flag,
    doc = "A nonempty CPB removal delay delta table follows."
)]
#[wire_transient(
    bp_num_cpb_removal_delay_deltas_minus1,
    domain = Numeric,
    doc = "Number of CPB removal delay deltas minus one."
)]
#[wire_transient(
    bp_cpb_cnt_minus1,
    domain = Numeric,
    doc = "Number of schedules per present HRD table minus one."
)]
#[wire_transient(
    bp_sublayer_initial_cpb_removal_delay_present_flag,
    domain = Flag,
    doc = "Each sublayer has its own signalled initial delays."
)]
#[wire_transient(
    bp_sublayer_dpb_output_offsets_present_flag,
    domain = Flag,
    doc = "DPB output offsets are present for the lower sublayers."
)]
#[wire_transient(
    bp_alt_cpb_params_present_flag,
    domain = Flag,
    doc = "The alternative CPB selection flag follows."
)]
#[wire_scope(delta, doc = "CPB removal delay delta at this index.")]
#[wire_scope(offset, doc = "Output offset for this lower temporal sublayer.")]
pub struct VvcBufferingPeriod {
    /// Width of each initial delay and offset minus one.
    #[wire(domain = Numeric)]
    pub bp_cpb_initial_removal_delay_length_minus1: u8,
    /// Width of CPB removal delay fields minus one.
    #[wire(domain = Numeric)]
    pub bp_cpb_removal_delay_length_minus1: u8,
    /// Width of DPB output delay fields minus one.
    #[wire(domain = Numeric)]
    pub bp_dpb_output_delay_length_minus1: u8,
    /// DU timing widths and their placement in PT or DUI.
    #[wire(domain = Structure)]
    pub du_hrd: Option<VvcDuHrd>,
    /// Selection of the reference AU for the CPB removal time.
    #[wire(domain = Flag)]
    pub bp_concatenation_flag: bool,
    /// Upper bound used for bitstream concatenation.
    #[wire(domain = Numeric)]
    pub bp_max_initial_removal_delay_for_concatenation: Option<u32>,
    /// CPB removal delay increment minus one.
    #[wire(domain = Numeric)]
    pub bp_cpb_removal_delay_delta_minus1: u32,
    /// Highest temporal sublayer described by this BP.
    #[wire(domain = Numeric)]
    pub bp_max_sublayers_minus1: u8,
    /// Signalled CPB delay deltas in table order.
    #[wire(domain = Numeric)]
    pub bp_cpb_removal_delay_delta_val: Vec<u32>,
    /// One row for the highest temporal sublayer, or all rows starting
    /// at TemporalId zero. Each row contains one to 32 CPB schedules.
    #[wire(domain = Structure, rename = "sublayer")]
    pub sublayers: Vec<Vec<VvcInitialCpb>>,
    /// Offsets relative to the highest sublayer, indexed from zero.
    #[wire(domain = Numeric)]
    pub bp_dpb_output_tid_offset: Vec<u64>,
    /// Signalled selection of the alternative CPB parameters.
    #[wire(domain = Flag)]
    pub bp_use_alt_cpb_params_flag: Option<bool>,
}

fn count(c: &mut impl BitCursor, field: FieldSpec, max: u64) -> WireCodecResult<usize> {
    c.try_map_ue(field, |v| {
        (v < max)
            .then(|| v as usize + 1)
            .ok_or(WireCodecError::InvalidData(
                "invalid VVC buffering period count",
            ))
    })
}

impl VvcBufferingPeriod {
    /// H.266 §D.3.2 signals NAL delay and offset together for every
    /// schedule. One coded entry recovers bp_nal_hrd_params_present_flag.
    pub fn nal_hrd_params_present(&self) -> bool {
        self.sublayers
            .first()
            .and_then(|row| row.first())
            .is_some_and(|entry| entry.bp_nal_initial_cpb_removal_delay.is_some())
    }

    /// TemporalId corresponding to `sublayers[0]`.
    pub fn first_sublayer(&self) -> u8 {
        if self.sublayers.len() == 1 {
            self.bp_max_sublayers_minus1
        } else {
            0
        }
    }

    pub(super) fn heap_bytes(&self) -> usize {
        size_of::<Self>()
            + buffer_bytes(&self.bp_cpb_removal_delay_delta_val)
            + buffer_bytes(&self.bp_dpb_output_tid_offset)
            + buffer_bytes(&self.sublayers)
            + self.sublayers.iter().map(buffer_bytes).sum::<usize>()
    }

    pub(super) fn decode(c: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let nal = c.bit(f.bp_nal_hrd_params_present_flag)?;
        let vcl = c.try_map_bit(f.bp_vcl_hrd_params_present_flag, |flag| {
            (nal || flag)
                .then_some(flag)
                .ok_or(WireCodecError::InvalidData(
                    "VVC buffering period without HRD parameters",
                ))
        })?;
        let initial = c.u8_bits(f.bp_cpb_initial_removal_delay_length_minus1, 5)?;
        let removal = c.u8_bits(f.bp_cpb_removal_delay_length_minus1, 5)?;
        let output = c.u8_bits(f.bp_dpb_output_delay_length_minus1, 5)?;
        let du_hrd = c
            .bit(f.bp_du_hrd_params_present_flag)?
            .then(|| c.scope(f.du_hrd, VvcDuHrd::decode))
            .transpose()?;
        let bp_concatenation_flag = c.bit(f.bp_concatenation_flag)?;
        let initial_width = u32::from(initial) + 1;
        let removal_width = u32::from(removal) + 1;
        let bp_max_initial_removal_delay_for_concatenation = c
            .bit(f.bp_additional_concatenation_info_present_flag)?
            .then(|| {
                c.u32_bits(
                    f.bp_max_initial_removal_delay_for_concatenation,
                    initial_width,
                )
            })
            .transpose()?;
        let bp_cpb_removal_delay_delta_minus1 =
            c.u32_bits(f.bp_cpb_removal_delay_delta_minus1, removal_width)?;
        let max =
            c.try_map_bits(f.bp_max_sublayers_minus1, 3, |v| {
                (v < super::MAX_SUBLAYERS as u64).then_some(v as u8).ok_or(
                    WireCodecError::InvalidData("invalid VVC buffering period sublayer count"),
                )
            })?;
        let mut deltas = Vec::new();
        if max > 0 && c.bit(f.bp_cpb_removal_delay_deltas_present_flag)? {
            let n = count(c, f.bp_num_cpb_removal_delay_deltas_minus1, MAX_DELTAS)?;
            deltas.reserve_exact(n);
            for i in 0..n {
                deltas.push(c.scope_indexed(f.delta, i as u32, |c| {
                    c.u32_bits(f.bp_cpb_removal_delay_delta_val, removal_width)
                })?);
            }
        }
        let schedules = count(c, f.bp_cpb_cnt_minus1, MAX_SCHEDULES)?;
        let first = if max > 0 && c.bit(f.bp_sublayer_initial_cpb_removal_delay_present_flag)? {
            0
        } else {
            max
        };
        let mut sublayers = Vec::with_capacity(usize::from(max - first) + 1);
        for i in first..=max {
            sublayers.push(c.scope_indexed(f.sublayers, u32::from(i), |c| {
                VvcInitialCpb::sublayer(c, schedules, initial_width, nal, vcl, du_hrd.is_some())
            })?);
        }
        let mut offsets = Vec::new();
        if max > 0 && c.bit(f.bp_sublayer_dpb_output_offsets_present_flag)? {
            offsets.reserve_exact(usize::from(max));
            for i in 0..max {
                offsets.push(
                    c.scope_indexed(f.offset, u32::from(i), |c| c.ue(f.bp_dpb_output_tid_offset))?,
                );
            }
        }
        let alt = c.try_map_bit(f.bp_alt_cpb_params_present_flag, |flag| {
            (!flag || du_hrd.is_none())
                .then_some(flag)
                .ok_or(WireCodecError::InvalidData(
                    "alternative CPB selection with VVC DU HRD",
                ))
        })?;
        let bp_use_alt_cpb_params_flag = alt
            .then(|| c.bit(f.bp_use_alt_cpb_params_flag))
            .transpose()?;
        Ok(Self {
            bp_cpb_initial_removal_delay_length_minus1: initial,
            bp_cpb_removal_delay_length_minus1: removal,
            bp_dpb_output_delay_length_minus1: output,
            du_hrd,
            bp_concatenation_flag,
            bp_max_initial_removal_delay_for_concatenation,
            bp_cpb_removal_delay_delta_minus1,
            bp_max_sublayers_minus1: max,
            bp_cpb_removal_delay_delta_val: deltas,
            sublayers,
            bp_dpb_output_tid_offset: offsets,
            bp_use_alt_cpb_params_flag,
        })
    }
}
