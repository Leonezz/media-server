//! H.265 Annex D, base-layer prefix SEI. The shared H.26x reader enforces
//! message boundaries, traces opaque tails and retains original EBSP offsets.

pub mod timing;

const BUFFERING_PERIOD: u32 = 0;
const PICTURE_TIMING: u32 = 1;
const RECOVERY_POINT: u32 = 6;
const ACTIVE_PARAMETER_SETS: u32 = 129;
const TIME_CODE: u32 = 136;
const UNIT_BUDGET: u64 = 4096;

use codec_h26x::{SeiReader, SeiRemainder};
use wire_codec::{
    BitCursor, FieldSpec, RbspBitCursor, SyntaxTree, WireCodecError, WireCodecResult, WireSchema,
};

use crate::{
    params::{HevcSpsId, HevcVpsId},
    slice::{HevcParameterSets, SliceSps, se, ue},
    vui::{Delays, Hrd},
};

#[derive(WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex D.2", semantics = "Annex D.3")]
#[wire_transient(
    bp_seq_parameter_set_id,
    doc = "SPS ID (0..15) selecting the HRD parameters for this buffering period and subsequent timing/recovery SEIs in the same NAL unit."
)]
#[wire_transient(
    irap_cpb_params_present_flag,
    doc = "When sub-picture HRD is absent, signals IRAP delay offsets and alternate initial CPB parameters."
)]
#[wire_transient(
    cpb_delay_offset,
    doc = "Unsigned offset in clock ticks (au_cpb_removal_delay_length_minus1 + 1 bits) adjusting CPB removal delays after an IRAP picture."
)]
#[wire_transient(
    dpb_delay_offset,
    doc = "Clock-tick offset adjusting the DPB output time of the associated CRA or BLA picture when its leading RASL pictures are absent."
)]
#[wire_transient(
    concatenation_flag,
    doc = "After the first picture, selects the previous buffering period (0) or the preceding non-discardable picture (1) as the nominal CPB removal time reference."
)]
#[wire_transient(
    au_cpb_removal_delay_delta_minus1,
    doc = "CPB removal delay increment in clock ticks minus one, measured from the preceding non-discardable picture for splicing."
)]
#[wire_scope(
    nal_cpb,
    doc = "Initial NAL HRD CPB removal delay and offset entries (plus alternate pair when IRAP or sub-picture HRD applies), indexed by SchedSelIdx."
)]
#[wire_transient(
    nal_initial_cpb_removal_delay,
    doc = "Nonzero default initial NAL CPB removal delay in 90 kHz ticks (initial_cpb_removal_delay_length_minus1 + 1 bits) for this schedule."
)]
#[wire_transient(
    nal_initial_cpb_removal_offset,
    doc = "Default initial NAL CPB removal delay offset in 90 kHz ticks (initial_cpb_removal_delay_length_minus1 + 1 bits) for this schedule."
)]
#[wire_transient(
    nal_initial_alt_cpb_removal_delay,
    doc = "Nonzero alternate initial NAL CPB removal delay in 90 kHz ticks (initial_cpb_removal_delay_length_minus1 + 1 bits) when IRAP or sub-picture HRD applies."
)]
#[wire_transient(
    nal_initial_alt_cpb_removal_offset,
    doc = "Alternate initial NAL CPB removal delay offset in 90 kHz ticks (initial_cpb_removal_delay_length_minus1 + 1 bits) when IRAP or sub-picture HRD applies."
)]
#[wire_scope(
    vcl_cpb,
    doc = "Initial VCL HRD CPB removal delay and offset entries (plus alternate pair when IRAP or sub-picture HRD applies), indexed by SchedSelIdx."
)]
#[wire_transient(
    vcl_initial_cpb_removal_delay,
    doc = "Nonzero default initial VCL CPB removal delay in 90 kHz ticks (initial_cpb_removal_delay_length_minus1 + 1 bits) for this schedule."
)]
#[wire_transient(
    vcl_initial_cpb_removal_offset,
    doc = "Default initial VCL CPB removal delay offset in 90 kHz ticks (initial_cpb_removal_delay_length_minus1 + 1 bits) for this schedule."
)]
#[wire_transient(
    vcl_initial_alt_cpb_removal_delay,
    doc = "Nonzero alternate initial VCL CPB removal delay in 90 kHz ticks (initial_cpb_removal_delay_length_minus1 + 1 bits) when IRAP or sub-picture HRD applies."
)]
#[wire_transient(
    vcl_initial_alt_cpb_removal_offset,
    doc = "Alternate initial VCL CPB removal delay offset in 90 kHz ticks (initial_cpb_removal_delay_length_minus1 + 1 bits) when IRAP or sub-picture HRD applies."
)]
#[wire_transient(
    use_alt_cpb_params_flag,
    doc = "Optional trailing flag (when more payload bits remain) selecting alternate (1) vs default (0) initial CPB parameters."
)]
#[wire_transient(
    au_cpb_removal_delay_minus1,
    doc = "Access-unit CPB removal delay minus 1 in clock ticks (au_cpb_removal_delay_length_minus1 + 1 bits) from the buffering period."
)]
#[wire_transient(
    pic_dpb_output_delay,
    doc = "DPB output delay in clock ticks (dpb_output_delay_length_minus1 + 1 bits) after CPB removal of the access unit."
)]
#[wire_transient(
    pic_dpb_output_du_delay,
    doc = "DPB output delay in clock sub-ticks (dpb_output_delay_du_length_minus1 + 1 bits) when sub-picture HRD parameters are present."
)]
#[wire_transient(
    num_decoding_units_minus1,
    doc = "Number of decoding units in the access unit minus 1 (bounded by picture CTB count), present when sub-picture CPB info is in pic_timing."
)]
#[wire_transient(
    du_common_cpb_removal_delay_flag,
    doc = "Selects a single shared decoding-unit CPB removal delay increment (1) vs per-decoding-unit increments (0)."
)]
#[wire_transient(
    du_common_cpb_removal_delay_increment_minus1,
    doc = "Shared decoding-unit CPB removal delay increment minus 1 in clock sub-ticks (du_cpb_removal_delay_increment_length_minus1 + 1 bits)."
)]
#[wire_scope(
    decoding_unit,
    doc = "Per-decoding-unit NALU count and optional CPB removal delay increment (omitted for the last unit or with common delay), indexed by decoding unit."
)]
#[wire_transient(
    num_nalus_in_du_minus1,
    doc = "Number of NAL units belonging to this decoding unit minus 1."
)]
#[wire_transient(
    du_cpb_removal_delay_increment_minus1,
    doc = "CPB removal delay increment minus 1 in clock sub-ticks (du_cpb_removal_delay_increment_length_minus1 + 1 bits) to the next decoding unit, present on non-final units when common delay is 0."
)]
#[wire_transient(
    recovery_poc_cnt,
    doc = "Signed POC offset to the recovery point picture in output order, bounded by the active SPS POC LSB range (or 16-bit signed range when unknown)."
)]
#[wire_transient(
    exact_match_flag,
    doc = "Indicates whether pictures from the recovery point onward exactly match (1) or approximate (0) decoding from an earlier IRAP."
)]
#[wire_transient(
    broken_link_flag,
    doc = "Indicates a broken bitstream link at this access unit (1), warning that pictures before the recovery point may contain artifacts."
)]
#[wire_transient(
    num_clock_ts,
    doc = "2-bit count (1..3, 0 invalid) of clock_timestamp slots in this time_code SEI message."
)]
#[wire_scope(
    clock_timestamp,
    doc = "One clock timestamp slot (presence flag and optional time-code fields), indexed from 0 to num_clock_ts - 1."
)]
#[wire_transient(
    clock_timestamp_flag,
    doc = "Indicates whether time-code fields follow in this clock_timestamp slot (1) or the slot is omitted (0)."
)]
#[wire_transient(
    units_field_based_flag,
    doc = "Indicates whether n_frames counts fields (1) or frames (0) in the clock timestamp calculation."
)]
#[wire_transient(
    counting_type,
    doc = "5-bit n_frames counting and drop-frame rule (0..6, values 7..31 are invalid)."
)]
#[wire_transient(
    full_timestamp_flag,
    doc = "When 1, seconds, minutes, and hours values follow unconditionally. When 0, each component is gated by its presence flag."
)]
#[wire_transient(
    discontinuity_flag,
    doc = "Indicates whether this clock timestamp is discontinuous (1) or continuous (0) relative to the previous one in output order."
)]
#[wire_transient(
    cnt_dropped_flag,
    doc = "Indicates that frame count values were skipped per counting_type (1)."
)]
#[wire_transient(
    n_frames,
    doc = "9-bit frame or field count component (0..511) of the clock timestamp."
)]
#[wire_transient(
    seconds_flag,
    doc = "Present when full_timestamp_flag is 0. 1 indicates seconds_value and minutes_flag follow."
)]
#[wire_transient(
    seconds_value,
    doc = "6-bit seconds component (0..59) of the clock timestamp, present when full_timestamp_flag or seconds_flag is 1."
)]
#[wire_transient(
    minutes_flag,
    doc = "Present when full_timestamp_flag is 0 and seconds_flag is 1. 1 indicates minutes_value and hours_flag follow."
)]
#[wire_transient(
    minutes_value,
    doc = "6-bit minutes component (0..59) of the clock timestamp, present when full_timestamp_flag or minutes_flag is 1."
)]
#[wire_transient(
    hours_flag,
    doc = "Present when full_timestamp_flag is 0 and minutes_flag is 1. 1 indicates hours_value follows."
)]
#[wire_transient(
    hours_value,
    doc = "5-bit hours component (0..23) of the clock timestamp, present when full_timestamp_flag or hours_flag is 1."
)]
#[wire_transient(
    time_offset_length,
    doc = "5-bit bit width (0..31) of the following signed time_offset_value field. 0 omits time_offset_value."
)]
#[wire_transient(
    time_offset_value,
    doc = "Signed offset in units of 1/vui_time_scale seconds, encoded in two's complement when time_offset_length is nonzero."
)]
struct Sei;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PictureTiming {
    frame_info: bool,
    delays: Option<Delays>,
    max_units: u64,
}

impl PictureTiming {
    fn from_sps(sps: &SliceSps) -> Option<Self> {
        timing::TimingContext::from_sps(sps, None).layout()
    }
}

// An SPS may have been advertised without ever being activated. Do not use
// insertion order or SPS ID to guess which syntax a picture timing SEI uses.
fn common<T: Eq>(sets: &HevcParameterSets, select: impl Fn(&SliceSps) -> T) -> Option<T> {
    let mut values = sets.sequences().map(select);
    let first = values.next()?;
    values.all(|value| value == first).then_some(first)
}

pub(crate) fn inspect(ebsp: &[u8], sets: &HevcParameterSets) -> SyntaxTree {
    let f = Sei::F;
    let mut timing = common(sets, PictureTiming::from_sps).flatten();
    let mut poc_bits = common(sets, |sps| sps.poc_lsb_bits);
    // Bound total tree growth across many CPB and decoding-unit lists in a NAL.
    let mut unit_budget = UNIT_BUDGET;
    codec_h26x::inspect_sei_with(
        ebsp,
        &[
            (ACTIVE_PARAMETER_SETS, "active_parameter_sets"),
            (TIME_CODE, "time_code"),
        ],
        |b, message| {
            let kind = message.kind;
            match kind {
                BUFFERING_PERIOD => {
                    // Discard any earlier selection before reading a new message.
                    timing = None;
                    poc_bits = None;
                    let id = buffering_sps(b)?;
                    let Some(sps) = sets.sequences().find(|s| s.sps.sps_id.get() == id) else {
                        return Ok(SeiRemainder::Opaque);
                    };
                    let Some(hrd) = sps.vui.hrd else {
                        return Ok(SeiRemainder::Opaque);
                    };
                    buffering_period(b, hrd, &mut unit_budget)?;
                    timing = PictureTiming::from_sps(sps);
                    poc_bits = Some(sps.poc_lsb_bits);
                }
                PICTURE_TIMING => {
                    let Some(layout) = timing else {
                        return Ok(SeiRemainder::Opaque);
                    };
                    pic_timing(b, layout, &mut unit_budget)?;
                }
                RECOVERY_POINT => {
                    // Without a known SPS only the widest legal POC range applies.
                    let limit = 1i64 << (poc_bits.unwrap_or(16) - 1);
                    se(b, f.recovery_poc_cnt, -limit, limit - 1)?;
                    b.bit(f.exact_match_flag)?;
                    b.bit(f.broken_link_flag)?;
                }
                ACTIVE_PARAMETER_SETS => {
                    timing = None;
                    poc_bits = None;
                    let (active, layers) =
                        active_parameter_sets(b, |id| sets.video(id).map(Into::into))?;
                    if let Some((vps_id, sps_id)) = active.base(layers)
                        && let Some(sps) = sets
                            .sequences()
                            .find(|s| s.sps.sps_id == sps_id && s.sps.vps_id == vps_id)
                    {
                        timing = PictureTiming::from_sps(sps);
                        poc_bits = Some(sps.poc_lsb_bits);
                    }
                    if layers.is_none() && active.active_seq_parameter_set_id[1].is_some() {
                        // No VPS to delimit the layer-dependent tail.
                        return Ok(SeiRemainder::Opaque);
                    }
                }
                TIME_CODE => time_code(b)?,
                _ => return Ok(SeiRemainder::Opaque),
            }
            Ok(SeiRemainder::Extension)
        },
    )
}

// ITU-T H.265 D.2.21. Fixed bounds keep every list on the stack even for
// a NAL containing many active-parameter-sets messages.
const MAX_ACTIVE_SPS: usize = 16;

#[derive(Debug, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H265_V10,syntax="Annex D.2.21",semantics="Annex D.3.21")]
#[wire_transient(
    num_sps_ids_minus1,
    doc = "Number of active SPS identifiers minus one."
)]
#[wire_scope(
    active_sps,
    doc = "An SPS potentially used by a layer of this access unit."
)]
#[wire_scope(layer, doc = "Association indexed by the VPS layer index.")]
struct ActiveParameterSets {
    /// Active VPS for the coded video sequence.
    active_video_parameter_set_id: HevcVpsId,
    /// All parameter sets needed for the CVS are contained in it.
    self_contained_cvs_flag: bool,
    /// No parameter sets are updated within the CVS.
    no_parameter_set_update_flag: bool,
    /// SPS IDs in the signalled order, starting with the internal base if present.
    active_seq_parameter_set_id: [Option<HevcSpsId>; MAX_ACTIVE_SPS],
    /// Index into the list for each explicitly mapped layer.
    layer_sps_idx: [Option<u8>; timing::MAX_LAYERS],
}

impl ActiveParameterSets {
    fn base(&self, layers: Option<timing::Layers>) -> Option<(HevcVpsId, HevcSpsId)> {
        // D.3.21 binds entry zero only to an internal, available base. For
        // a standalone SPS/PPS capture keep the single-entry inference.
        let usable = match layers {
            Some(l) => l.internal && l.available,
            None => self.active_seq_parameter_set_id[1].is_none(),
        };
        usable.then_some((
            self.active_video_parameter_set_id,
            self.active_seq_parameter_set_id[0]?,
        ))
    }
}

fn active_parameter_sets(
    b: &mut SeiReader<'_>,
    lookup: impl FnOnce(HevcVpsId) -> Option<timing::Layers>,
) -> WireCodecResult<(ActiveParameterSets, Option<timing::Layers>)> {
    let f = ActiveParameterSets::F;
    let vps = HevcVpsId::from_4bits(b.u8_bits(f.active_video_parameter_set_id, 4)?);
    let layers = lookup(vps);
    let mut active = ActiveParameterSets {
        active_video_parameter_set_id: vps,
        self_contained_cvs_flag: b.bit(f.self_contained_cvs_flag)?,
        no_parameter_set_update_flag: b.bit(f.no_parameter_set_update_flag)?,
        active_seq_parameter_set_id: [None; MAX_ACTIVE_SPS],
        layer_sps_idx: [None; timing::MAX_LAYERS],
    };
    // D.3.21 also caps the list by the SPSs referenced by this AU.
    // F.3.1 allows at most one picture per layer, and §7.4.7.1 requires
    // one slice_pic_parameter_set_id across that picture. The VPS layer
    // count (§7.4.3.1) is therefore an upper bound, not a required count.
    let limit = (MAX_ACTIVE_SPS - 1) as u64;
    let last = ue(
        b,
        f.num_sps_ids_minus1,
        layers.map_or(limit, |l| limit.min(l.last.into())),
    )?;
    for i in 0..=last {
        let id = b.scope_indexed(f.active_sps, i as u32, |b| {
            b.try_map_ue(f.active_seq_parameter_set_id, |v| {
                HevcSpsId::try_from_u64(v)
                    .map_err(|_| WireCodecError::InvalidData("HEVC active SPS ID out of range"))
            })
        })?;
        active.active_seq_parameter_set_id[i as usize] = Some(id);
    }
    if let Some(layers) = layers {
        for i in u8::from(layers.internal)..=layers.last {
            let index = b.scope_indexed(f.layer, i.into(), |b| ue(b, f.layer_sps_idx, last))?;
            active.layer_sps_idx[usize::from(i)] = Some(index as u8);
        }
    }
    Ok((active, layers))
}

fn bounded(b: &mut SeiReader<'_>, field: FieldSpec, width: u32, max: u64) -> WireCodecResult<()> {
    b.try_map_bits(field, width, |v| {
        (v <= max)
            .then_some(())
            .ok_or(WireCodecError::InvalidData("HEVC SEI field out of range"))
    })
}

fn time_code(b: &mut SeiReader<'_>) -> WireCodecResult<()> {
    let f = Sei::F;
    let count = b.try_map_bits(f.num_clock_ts, 2, |n| {
        (n != 0)
            .then_some(n as u32)
            .ok_or(WireCodecError::InvalidData("zero HEVC clock count"))
    })?;
    for i in 0..count {
        b.scope_indexed(f.clock_timestamp, i, |b| -> WireCodecResult<()> {
            if !b.bit(f.clock_timestamp_flag)? {
                return Ok(());
            }
            b.bit(f.units_field_based_flag)?;
            bounded(b, f.counting_type, 5, 6)?;
            let full = b.bit(f.full_timestamp_flag)?;
            b.bit(f.discontinuity_flag)?;
            b.bit(f.cnt_dropped_flag)?;
            b.bits(f.n_frames, 9)?;
            if full || b.bit(f.seconds_flag)? {
                bounded(b, f.seconds_value, 6, 59)?;
                if full || b.bit(f.minutes_flag)? {
                    bounded(b, f.minutes_value, 6, 59)?;
                    if full || b.bit(f.hours_flag)? {
                        bounded(b, f.hours_value, 5, 23)?;
                    }
                }
            }
            let bits = b.u32_bits(f.time_offset_length, 5)?;
            if bits > 0 {
                b.signed_bits(f.time_offset_value, bits)?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

fn buffering_sps(b: &mut SeiReader<'_>) -> WireCodecResult<u8> {
    Ok(ue(b, Sei::F.bp_seq_parameter_set_id, 15)? as u8)
}

fn buffering_period(b: &mut SeiReader<'_>, hrd: Hrd, budget: &mut u64) -> WireCodecResult<()> {
    let schedules = u64::from(hrd.cpb_count)
        * (u64::from(hrd.nal_hrd_parameters_present_flag)
            + u64::from(hrd.vcl_hrd_parameters_present_flag));
    *budget = budget
        .checked_sub(schedules)
        .ok_or(WireCodecError::InvalidData(
            "HEVC CPB inspection limit exceeded",
        ))?;
    let f = Sei::F;
    let sub_pic = hrd.delays.sub_pic.is_some();
    let irap = !sub_pic && b.bit(f.irap_cpb_params_present_flag)?;
    if irap {
        b.bits(f.cpb_delay_offset, hrd.delays.au_bits)?;
        b.bits(f.dpb_delay_offset, hrd.delays.dpb_bits)?;
    }
    b.bit(f.concatenation_flag)?;
    b.bits(f.au_cpb_removal_delay_delta_minus1, hrd.delays.au_bits)?;
    for (present, scope, delay, offset, alt_delay, alt_offset) in [
        (
            hrd.nal_hrd_parameters_present_flag,
            f.nal_cpb,
            f.nal_initial_cpb_removal_delay,
            f.nal_initial_cpb_removal_offset,
            f.nal_initial_alt_cpb_removal_delay,
            f.nal_initial_alt_cpb_removal_offset,
        ),
        (
            hrd.vcl_hrd_parameters_present_flag,
            f.vcl_cpb,
            f.vcl_initial_cpb_removal_delay,
            f.vcl_initial_cpb_removal_offset,
            f.vcl_initial_alt_cpb_removal_delay,
            f.vcl_initial_alt_cpb_removal_offset,
        ),
    ] {
        if present {
            for i in 0..hrd.cpb_count {
                b.scope_indexed(scope, i, |b| -> WireCodecResult<()> {
                    for (delay, offset) in [(delay, offset), (alt_delay, alt_offset)]
                        .into_iter()
                        .take(if irap || sub_pic { 2 } else { 1 })
                    {
                        b.try_map_bits(delay, hrd.initial_bits, |n| {
                            (n != 0).then_some(n).ok_or(WireCodecError::InvalidData(
                                "zero initial CPB removal delay",
                            ))
                        })?;
                        b.bits(offset, hrd.initial_bits)?;
                    }
                    Ok(())
                })?;
            }
        }
    }
    if b.more_rbsp_data() {
        b.bit(f.use_alt_cpb_params_flag)?;
    }
    Ok(())
}

fn pic_timing(
    b: &mut SeiReader<'_>,
    layout: PictureTiming,
    unit_budget: &mut u64,
) -> WireCodecResult<Option<timing::LocatedInfo>> {
    let f = Sei::F;
    let info = layout
        .frame_info
        .then(|| timing::LocatedInfo::read(b))
        .transpose()?;
    let Some(delays) = layout.delays else {
        return Ok(info);
    };
    b.bits(f.au_cpb_removal_delay_minus1, delays.au_bits)?;
    b.bits(f.pic_dpb_output_delay, delays.dpb_bits)?;
    let Some(sub) = delays.sub_pic else {
        return Ok(info);
    };
    b.bits(f.pic_dpb_output_du_delay, sub.dpb_delay_du_bits)?;
    if sub.in_pic_timing {
        let last = b.try_map_ue(f.num_decoding_units_minus1, |v| {
            if v >= layout.max_units || v >= *unit_budget {
                return Err(WireCodecError::InvalidData(
                    "HEVC decoding unit count exceeds picture or inspection limit",
                ));
            }
            Ok(v as u32)
        })?;
        *unit_budget -= u64::from(last) + 1;
        let common_delay = b.bit(f.du_common_cpb_removal_delay_flag)?;
        if common_delay {
            b.bits(
                f.du_common_cpb_removal_delay_increment_minus1,
                sub.du_increment_bits,
            )?;
        }
        for i in 0..=last {
            b.scope_indexed(f.decoding_unit, i, |b| -> WireCodecResult<()> {
                ue(b, f.num_nalus_in_du_minus1, u64::from(u32::MAX) - 1)?;
                if !common_delay && i < last {
                    b.bits(
                        f.du_cpb_removal_delay_increment_minus1,
                        sub.du_increment_bits,
                    )?;
                }
                Ok(())
            })?;
        }
    }
    Ok(info)
}

#[cfg(test)]
mod tests {
    use tokio_util::bytes::Bytes;
    use wire_codec::{
        BitPos, BitWrite, MsbBitWriter, NodeStatus, SyntaxNode, SyntaxValue, WireInspect,
        WireInspectWith, ebsp::rbsp_vec_to_ebsp_bytes,
    };

    use super::*;
    use crate::{
        nalu::HevcNalUnit,
        ptl::{HevcProfileTierLevel, HevcSubLayerCountMinus1},
    };

    fn field<'a>(tree: &'a SyntaxTree, path: &str) -> &'a SyntaxNode {
        tree.find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path} in {tree}"))
    }

    // Two temporal layers. The first has two schedules per HRD, the second
    // infers one from low_delay_hrd_flag. Toggling the AU delay width lets
    // this fixture exercise ambiguous SPS selections.
    fn sps(id: u64, au_bits: u64, count_minus1: u64) -> Bytes {
        sequence(id, false, Some((au_bits, count_minus1)))
    }

    fn sequence(id: u64, field_sequence: bool, hrd: Option<(u64, u64)>) -> Bytes {
        let mut b = MsbBitWriter::new();
        b.write_bits(8, 3).unwrap(); // VPS 0, two temporal layers, nested
        HevcProfileTierLevel::default()
            .write_rbsp(&mut b, HevcSubLayerCountMinus1::try_new(1).unwrap())
            .unwrap();
        for value in [id, 1, 64, 64] {
            b.write_ue(value).unwrap();
        }
        b.write_bit(false); // no crop
        for _ in 0..3 {
            b.write_ue(0).unwrap(); // bit depths and POC width
        }
        b.write_bit(false); // ordering for highest layer only
        for value in [1, 0, 0, 0, 2, 0, 0, 0, 0] {
            b.write_ue(value).unwrap(); // 32x32 CTBs
        }
        b.write_bits(4, 0).unwrap(); // no scaling, AMP, SAO or PCM
        b.write_ue(0).unwrap(); // no short-term RPS
        b.write_bits(4, 1).unwrap(); // no long-term, MVP, smoothing. VUI present.
        b.write_bits(5, 0).unwrap();
        b.write_bit(field_sequence);
        b.write_bit(true); // frame info
        b.write_bit(false); // no default display window
        b.write_bit(hrd.is_some());
        if let Some((au_bits, count_minus1)) = hrd {
            b.write_bits(32, 1001).unwrap();
            b.write_bits(32, 30000).unwrap();
            b.write_bits(2, 1).unwrap(); // no POC timing, HRD present
            b.write_bits(3, 7).unwrap(); // NAL and VCL HRD, sub-picture
            b.write_bits(8, 2).unwrap();
            b.write_bits(5, 2).unwrap(); // 3-bit DU increment
            b.write_bit(true); // DU info in pic_timing
            b.write_bits(5, 3).unwrap(); // 4-bit DU delay
            b.write_bits(12, 0).unwrap(); // three scales
            for bits in [6, au_bits, 5] {
                b.write_bits(5, bits - 1).unwrap();
            }
            b.write_bit(true); // fixed_pic_rate_general_flag
            b.write_ue(0).unwrap();
            b.write_ue(count_minus1).unwrap();
            for layer in 0..=1 {
                if layer == 1 {
                    b.write_bits(3, 1).unwrap(); // variable rate, low delay
                }
                for _ in 0..2 {
                    for i in 0..(2 - layer) {
                        for _ in 0..4 {
                            b.write_ue(i).unwrap();
                        }
                        b.write_bit(true);
                    }
                }
            }
        }
        b.write_bits(2, 0).unwrap(); // no restrictions or SPS extensions
        b.write_rbsp_trailing_bits();
        let mut nal = vec![0x42, 1];
        nal.extend_from_slice(&b.into_ebsp_bytes());
        nal.into()
    }

    fn picture(last: u64, common: bool) -> Vec<u8> {
        let mut b = MsbBitWriter::new();
        b.write_bits(7, 0b0010011).unwrap(); // pic_struct=2, scan=1, duplicate
        b.write_bits(8, 7).unwrap();
        b.write_bits(5, 3).unwrap();
        b.write_bits(4, 9).unwrap();
        b.write_ue(last).unwrap();
        b.write_bit(common);
        if common {
            b.write_bits(3, 5).unwrap();
        }
        b.write_ue(0).unwrap();
        if !common {
            b.write_bits(3, 6).unwrap();
        }
        b.write_ue(2).unwrap();
        if !b.is_byte_aligned() {
            b.write_rbsp_trailing_bits();
        }
        b.into_vec()
    }

    fn prefix_body(messages: &[(u8, &[u8])]) -> Bytes {
        let mut body = Vec::new();
        for &(kind, payload) in messages {
            body.extend([kind, payload.len() as u8]);
            body.extend_from_slice(payload);
        }
        body.push(0x80);
        rbsp_vec_to_ebsp_bytes(body)
    }

    fn prefix(sets: &HevcParameterSets, messages: &[(u8, &[u8])]) -> SyntaxTree {
        let mut raw = vec![0x4e, 1];
        raw.extend_from_slice(&prefix_body(messages));
        HevcNalUnit::inspect_slice_with(&raw, sets).tree
    }

    #[test]
    fn field_info_has_one_physical_source_across_escaped_messages_and_hrd() {
        use timing::{FrameFieldInfo, PictureStructure, SourceScanType, TimingContext};
        use wire_codec::{BitHit, FieldRole};

        let config = sequence(0, true, Some((8, 1)));
        let sps_tree = HevcNalUnit::inspect_bytes(config.clone()).tree;
        let flag = field(&sps_tree, "field_seq_flag");
        assert_eq!(flag.role(), FieldRole::Stored);
        assert_eq!(flag.value, SyntaxValue::Bool(true));
        assert_eq!(sps_tree.node_at_bit(flag.span.start), BitHit::Node(flag.id));
        let mut sets = HevcParameterSets::default();
        assert!(sets.observe_bytes(config));
        let timing = TimingContext::from_sps(sets.sequences().next().unwrap(), None);
        assert!(timing.field_sequence() && timing.expects_info());
        let payload = picture(1, true);
        // Unregistered payload type, including an escape before the timing message.
        let mut rbsp = vec![200, 4, 0, 0, 1, 0x55, 1, payload.len() as u8];
        rbsp.extend_from_slice(&payload);
        rbsp.push(0x80);
        let ebsp = rbsp_vec_to_ebsp_bytes(rbsp);
        let read = |data: &[u8]| timing.read_prefix(data, &mut || false);
        let found = read(&ebsp).unwrap().unwrap();
        assert_eq!(
            found.info,
            FrameFieldInfo {
                pic_struct: PictureStructure::Bottom,
                source_scan_type: SourceScanType::Progressive,
                duplicate_flag: true,
            }
        );
        assert_eq!(found.span.start, BitPos::from_byte(9));
        assert_eq!(found.span.end, BitPos::new(9, 7));
        let tree = prefix(&sets, &[(200, &[0, 0, 1, 0x55]), (1, &payload)]);
        assert!(tree.diagnostics.is_empty(), "{tree}");
        let mut next = found.span.start.shifted_bytes(2);
        for (name, width) in [
            ("pic_struct", 4),
            ("source_scan_type", 2),
            ("duplicate_flag", 1),
        ] {
            let node = field(&tree, &format!("message[1].payload.{name}"));
            assert_eq!(node.role(), FieldRole::Stored);
            assert_eq!(node.span.start, next);
            assert_eq!(node.span.effective_bits, width);
            assert_eq!(tree.node_at_bit(next), BitHit::Node(node.id));
            next = node.span.end;
        }
        assert_eq!(next, found.span.end.shifted_bytes(2));
        for n in 0..ebsp.len() {
            assert!(read(&ebsp[..n]).is_err(), "truncation at {n}");
        }
        assert!(matches!(
            timing.read_prefix(&ebsp, &mut || true),
            Err(codec_h26x::SeiError::Cancelled)
        ));
        // A different SPS advertised later must not affect a selected picture.
        assert!(sets.observe_bytes(sps(1, 7, 1)));
        assert!(
            prefix(&sets, &[(1, &payload)])
                .find_by_path("pic_struct")
                .is_none()
        );
        assert_eq!(read(&ebsp).unwrap(), Some(found));
    }

    #[test]
    fn timing_rejects_conflicts_reserved_values_and_errors_after_the_seven_bits() {
        use timing::{PictureStructure, SourceScanType, TimingContext};

        let mut sets = HevcParameterSets::default();
        assert!(sets.observe_bytes(sequence(0, false, None)));
        let context = TimingContext::from_sps(sets.sequences().next().unwrap(), None);
        assert!(!context.field_sequence());
        let read = |data: &[u8]| context.read_prefix(data, &mut || false);
        assert_eq!(read(&[200, 1, 0xaa, 0x80]).unwrap(), None);
        for code in 0..=15u8 {
            let value = code << 4 | 1;
            let signal = read(&[1, 1, value, 0x80]);
            let tree = prefix(&sets, &[(1, &[value])]);
            let node = field(&tree, "pic_struct");
            if code <= 12 {
                assert_eq!(u8::from(signal.unwrap().unwrap().info.pic_struct), code);
                assert_eq!(node.value, SyntaxValue::UInt(u64::from(code)));
            } else {
                assert!(PictureStructure::try_from(code).is_err());
                assert!(signal.is_err());
                assert_eq!(node.status, NodeStatus::Invalid);
            }
        }
        for code in 0..=3u8 {
            let value = code << 2 | 1;
            let signal = read(&[1, 1, value, 0x80]);
            if code < 3 {
                assert_eq!(
                    u8::from(signal.unwrap().unwrap().info.source_scan_type),
                    code
                );
            } else {
                assert!(SourceScanType::try_from(code).is_err());
                assert!(signal.is_err());
                assert_eq!(
                    field(&prefix(&sets, &[(1, &[value])]), "source_scan_type").status,
                    NodeStatus::Invalid
                );
            }
        }
        assert!(read(&[1, 1, 0x11, 1, 1, 0x11, 0x80]).unwrap().is_some());
        assert!(read(&[1, 1, 0x11, 1, 1, 0x21, 0x80]).is_err());
        assert!(read(&[1, 1, 0x11, 200, 2, 0x80]).is_err());
        assert!(read(&[1, 1, 0x11, 0x80, 0x80]).is_err());
    }

    #[test]
    fn vui_traces_both_hrds_and_bounds_schedule_counts() {
        let tree = HevcNalUnit::inspect_bytes(sps(0, 8, 1)).tree;
        assert!(tree.diagnostics.is_empty(), "{tree}");
        assert_eq!(
            field(&tree, "vui_parameters.vui_time_scale").value,
            SyntaxValue::UInt(30000)
        );
        assert_eq!(
            field(
                &tree,
                "sub_layer[0].vcl_sub_layer_hrd_parameters[1].bit_rate_du_value_minus1"
            )
            .value,
            SyntaxValue::UInt(1)
        );
        assert_eq!(
            field(
                &tree,
                "sub_layer[1].nal_sub_layer_hrd_parameters[0].cbr_flag"
            )
            .value,
            SyntaxValue::Bool(true)
        );
        assert!(tree.find_by_path("sub_layer[1].cpb_cnt_minus1").is_none());
        let invalid = sps(0, 8, 32);
        assert!(!HevcParameterSets::default().observe_bytes(invalid.clone()));
        let bad = HevcNalUnit::inspect_bytes(invalid).tree;
        assert_eq!(field(&bad, "cpb_cnt_minus1").status, NodeStatus::Invalid);
    }

    #[test]
    fn buffering_period_selects_an_sps_only_within_this_nal() {
        let mut sets = HevcParameterSets::default();
        assert!(sets.observe_bytes(sps(0, 8, 1)));
        assert!(sets.observe_bytes(sps(1, 8, 1)));
        let pt = picture(1, false);
        let tree = prefix(&sets, &[(1, &pt)]);
        assert!(tree.diagnostics.is_empty(), "{tree}");
        assert_eq!(
            field(&tree, "pic_dpb_output_du_delay").value,
            SyntaxValue::UInt(9)
        );
        assert_eq!(
            field(
                &tree,
                "decoding_unit[0].du_cpb_removal_delay_increment_minus1"
            )
            .value,
            SyntaxValue::UInt(6)
        );
        assert!(
            tree.find_by_path("decoding_unit[1].du_cpb_removal_delay_increment_minus1")
                .is_none()
        );
        assert!(sets.observe_bytes(sps(0, 7, 1)));
        let ambiguous = prefix(&sets, &[(1, &pt)]);
        assert!(ambiguous.find_by_path("pic_struct").is_none());
        assert!(ambiguous.find_by_path("timing_context").is_some());
        assert!(ambiguous.find_by_path("payload_bytes").is_some());

        let mut bp = MsbBitWriter::new();
        bp.write_ue(1).unwrap();
        bp.write_bit(false); // concatenation_flag, irap flag absent
        bp.write_bits(8, 0).unwrap();
        for value in 1..=16 {
            bp.write_bits(6, value).unwrap();
        }
        bp.write_bit(true); // use_alt_cpb_params_flag
        bp.write_rbsp_trailing_bits();
        let bp = bp.into_vec();
        let pt = picture(1, true);
        let messages = [(0, bp.as_slice()), (1, pt.as_slice())];
        let tree = prefix(&sets, &messages);
        let body = prefix_body(&messages);
        for sps in sets.sequences() {
            let read = timing::TimingContext::from_sps(sps, None).read_prefix(&body, &mut || false);
            if sps.sps.sps_id.get() == 1 {
                assert!(read.unwrap().is_some());
            } else {
                assert!(read.is_err());
            }
        }
        assert!(tree.diagnostics.is_empty(), "{tree}");
        assert_eq!(
            field(&tree, "vcl_cpb[1].vcl_initial_alt_cpb_removal_offset").value,
            SyntaxValue::UInt(16)
        );
        assert_eq!(
            field(&tree, "use_alt_cpb_params_flag").value,
            SyntaxValue::Bool(true)
        );
        assert_eq!(
            field(&tree, "message[1].payload.au_cpb_removal_delay_minus1")
                .span
                .effective_bits,
            8
        );
        assert_eq!(
            field(&tree, "du_common_cpb_removal_delay_increment_minus1").value,
            SyntaxValue::UInt(5)
        );
        assert_eq!(
            field(&tree, "decoding_unit[1].num_nalus_in_du_minus1").value,
            SyntaxValue::UInt(2)
        );
        assert!(
            prefix(&sets, &[(1, &pt)])
                .find_by_path("pic_struct")
                .is_none()
        );
    }

    #[test]
    fn missing_or_truncated_timing_preserves_the_next_signed_recovery_point() {
        let mut sets = HevcParameterSets::default();
        assert!(sets.observe_bytes(sps(0, 8, 1)));
        let tree = prefix(&sets, &[(0, &[0x50]), (1, &[0xff]), (6, &[0x2d])]); // unknown SPS 1
        assert!(tree.diagnostics.is_empty(), "{tree}");
        assert!(tree.find_by_path("pic_struct").is_none());
        assert_eq!(
            field(&tree, "message[0].payload.payload_bits")
                .span
                .effective_bits,
            5
        );
        let tree = prefix(&sets, &[(1, &[0x01]), (6, &[0x2d])]);
        assert_eq!(
            field(&tree, "au_cpb_removal_delay_minus1").status,
            NodeStatus::Truncated
        );
        let recovery = field(&tree, "message[1].payload.recovery_poc_cnt");
        assert_eq!(recovery.value, SyntaxValue::Int(-2));
        assert_eq!(recovery.span.start, BitPos::from_byte(7));
        assert_eq!(
            field(&tree, "exact_match_flag").value,
            SyntaxValue::Bool(true)
        );
        assert_eq!(
            field(&tree, "broken_link_flag").value,
            SyntaxValue::Bool(false)
        );
        let oversized = prefix(&sets, &[(1, &picture(4, false))]);
        assert_eq!(
            field(&oversized, "num_decoding_units_minus1").status,
            NodeStatus::Invalid
        );
        for header in [[0x50, 1], [0x4e, 9]] {
            let raw = [header[0], header[1], 6, 1, 0x2d, 0x80];
            let tree = HevcNalUnit::inspect_slice_with(&raw, &sets).tree;
            assert!(tree.find_by_path("recovery_poc_cnt").is_none());
        }
    }

    #[test]
    fn active_sets_use_the_embedded_base_and_consume_layer_indices() {
        use crate::params::{HevcMaxLayersMinus1, HevcVps};
        use wire_codec::WireEncode;

        let vps = HevcVps {
            max_layers_minus1: HevcMaxLayersMinus1::try_new(1).unwrap(),
            ..Default::default()
        };
        let mut sets = HevcParameterSets::default();
        assert!(sets.observe_bytes(vps.to_nalu().encode_to_bytes().unwrap()));
        assert!(sets.observe_bytes(sequence(0, true, None)));
        assert!(sets.observe_bytes(sps(1, 8, 1)));
        // VPS 0, both flags, two entries (0, 1), layer_sps_idx[1] = 1.
        // The last ue(v) ends on the byte boundary without a padding bit.
        let messages = [(129, [0x0d, 0x52].as_slice()), (1, [0x11].as_slice())];
        let body = prefix_body(&messages);
        let tree = prefix(&sets, &messages);
        assert!(tree.diagnostics.is_empty(), "{tree}");
        let map = field(&tree, "layer[1].layer_sps_idx");
        assert_eq!(map.value, SyntaxValue::UInt(1));
        assert_eq!(map.span.start, BitPos::new(5, 5));
        assert_eq!(map.span.effective_bits, 3);
        assert_eq!(field(&tree, "pic_struct").value, SyntaxValue::UInt(1));
        for sequence in sets.sequences() {
            let context = timing::TimingContext::from_sps(sequence, Some((&vps).into()));
            let read = context.read_prefix(&body, &mut || false);
            if sequence.sps.sps_id == HevcSpsId::ZERO {
                assert_eq!(
                    read.unwrap().unwrap().info.pic_struct,
                    timing::PictureStructure::Top
                );
                // Three IDs [0, 1, 2] cannot be referenced by the two
                // pictures at most in this VPS. layer_sps_idx[1] = 2 is
                // otherwise a valid index into that list.
                let over = [(129, [0x0d, 0xd3, 0x70].as_slice()), (1, [0x11].as_slice())];
                assert!(
                    context
                        .read_prefix(&prefix_body(&over), &mut || false)
                        .is_err()
                );
                assert_eq!(
                    field(&prefix(&sets, &over), "num_sps_ids_minus1").status,
                    NodeStatus::Invalid
                );
                // 011 is index two, outside the signalled list.
                let invalid = [(129, [0x0d, 0x53].as_slice()), (1, [0x11].as_slice())];
                assert!(
                    context
                        .read_prefix(&prefix_body(&invalid), &mut || false)
                        .is_err()
                );
                assert!(!prefix(&sets, &invalid).diagnostics.is_empty());
                assert!(
                    context
                        .read_prefix(&prefix_body(&[(129, &[0x0d])]), &mut || false)
                        .is_err()
                );
            } else {
                assert!(read.is_err());
            }
        }
    }

    #[test]
    fn active_sets_only_select_one_matching_sequence_within_the_same_prefix() {
        let mut sets = HevcParameterSets::default();
        assert!(sets.observe_bytes(sps(0, 7, 1)));
        assert!(sets.observe_bytes(sps(1, 8, 1)));
        let pt = picture(1, false);
        let selected = [0x0e, 0xa0]; // VPS 0, both flags, SPS 1
        let messages = [(129, selected.as_slice()), (1, pt.as_slice())];
        let tree = prefix(&sets, &messages);
        let body = prefix_body(&messages);
        for sps in sets.sequences() {
            let read = timing::TimingContext::from_sps(sps, None).read_prefix(&body, &mut || false);
            if sps.sps.sps_id.get() == 1 {
                assert!(read.unwrap().is_some());
            } else {
                assert!(read.is_err());
            }
        }
        assert!(tree.diagnostics.is_empty(), "{tree}");
        assert_eq!(
            field(&tree, "message[0].payload_type").meaning.as_deref(),
            Some("active_parameter_sets")
        );
        let id = field(&tree, "active_sps[0].active_seq_parameter_set_id");
        assert_eq!(id.value, SyntaxValue::UInt(1));
        assert_eq!(id.span.start, BitPos::new(4, 7));
        assert_eq!(
            field(&tree, "au_cpb_removal_delay_minus1")
                .span
                .effective_bits,
            8
        );
        assert!(
            prefix(&sets, &[(1, &pt)])
                .find_by_path("timing_context")
                .is_some()
        );

        // Multiple IDs and an unmatched VPS both revoke any earlier selection.
        for aps in [[0x0d, 0x54], [0x1e, 0xa0]] {
            let tree = prefix(&sets, &[(129, &selected), (129, &aps), (1, &pt)]);
            assert!(tree.diagnostics.is_empty(), "{tree}");
            assert!(tree.find_by_path("pic_struct").is_none());
            if aps[0] == 0x0d {
                assert_eq!(
                    field(&tree, "active_sps[1].active_seq_parameter_set_id").value,
                    SyntaxValue::UInt(1)
                );
            }
        }
        for (aps, name) in [
            ([0x0c, 0x23], "num_sps_ids_minus1"),
            ([0x0e, 0x11], "active_seq_parameter_set_id"),
        ] {
            let tree = prefix(&sets, &[(129, &aps), (6, &[0x2d])]);
            assert_eq!(field(&tree, name).status, NodeStatus::Invalid);
            assert_eq!(field(&tree, "recovery_poc_cnt").value, SyntaxValue::Int(-2));
        }
    }

    #[test]
    fn time_code_traces_full_absent_and_partial_clocks_without_an_sps() {
        // FFmpeg trace_headers cross-check. Full 23:45:59, absent, then
        // seconds only. Wire bit positions include the two-byte NAL header.
        let payload = [
            0xf2, 0x59, 0x67, 0x76, 0xdc, 0xfd, 0xd0, 0, 0x36, 0x60, 0x10,
        ];
        let sets = HevcParameterSets::default();
        let tree = prefix(&sets, &[(136, &payload)]);
        assert!(tree.diagnostics.is_empty(), "{tree}");
        assert_eq!(
            field(&tree, "payload_type").meaning.as_deref(),
            Some("time_code")
        );
        assert_eq!(
            field(&tree, "clock_timestamp[0].n_frames").value,
            SyntaxValue::UInt(300)
        );
        assert_eq!(
            field(&tree, "clock_timestamp[0].hours_value").value,
            SyntaxValue::UInt(23)
        );
        assert!(
            tree.find_by_path("clock_timestamp[0].seconds_flag")
                .is_none()
        );
        let offset = field(&tree, "clock_timestamp[0].time_offset_value");
        assert_eq!(offset.span.start, BitPos::from_total_bits(0, 75));
        assert_eq!(offset.value, SyntaxValue::Int(-9));
        assert_eq!(offset.span.effective_bits, 7);
        assert_eq!(
            field(&tree, "clock_timestamp[1].clock_timestamp_flag").value,
            SyntaxValue::Bool(false)
        );
        assert_eq!(
            field(&tree, "clock_timestamp[2].seconds_value").value,
            SyntaxValue::UInt(12)
        );
        assert!(
            tree.find_by_path("clock_timestamp[2].minutes_value")
                .is_none()
        );
        assert!(
            tree.find_by_path("clock_timestamp[2].time_offset_value")
                .is_none()
        );

        for (payload, name, status) in [
            (0x20, "num_clock_ts", NodeStatus::Invalid),
            (0x60, "counting_type", NodeStatus::Truncated),
        ] {
            let tree = prefix(&sets, &[(136, &[payload]), (6, &[0x2d])]);
            assert_eq!(field(&tree, name).status, status);
            assert_eq!(field(&tree, "recovery_poc_cnt").value, SyntaxValue::Int(-2));
        }
    }
}
