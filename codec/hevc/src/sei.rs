//! H.265 Annex D, base-layer prefix SEI. The shared H.26x reader enforces
//! message boundaries, traces opaque tails and retains original EBSP offsets.

use codec_h26x::{ClockTime, Sei, SeiError, SeiPayload, SeiReader, SeiSyntax};
use wire_codec::{
    BitCursor, FieldSpec, InspectReport, RbspBitCursor, WireCodecError, WireCodecResult, WireSchema,
};

use crate::{
    slice::{HevcParameterSets, SliceSps, se, ue},
    vui::SeiHrd,
};

/// Syntax selected by a base-layer HEVC prefix SEI message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Payload {
    BufferingPeriod(BufferingPeriod),
    PictureTiming(PictureTiming),
    RecoveryPoint(RecoveryPoint),
    ActiveParameterSets(ActiveParameterSets),
    TimeCode(TimeCode),
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex D.2", semantics = "Annex D.3")]
pub struct BufferingPeriod {
    #[wire(
        domain = Identifier,
        doc = "SPS ID (0..15) selecting the HRD parameters for this buffering period and subsequent timing/recovery SEIs in the same NAL unit."
    )]
    pub bp_seq_parameter_set_id: u8,
    /// CPB and DPB timing for the selected SPS. Omitted when that SPS or its HRD parameters are unavailable.
    #[wire(domain = Structure)]
    pub parameters: Option<PeriodParameters>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex D.2", semantics = "Annex D.3")]
#[wire_transient(
    irap_cpb_params_present_flag,
    domain = Flag,
    doc = "When sub-picture HRD is absent, signals IRAP delay offsets and alternate initial CPB parameters."
)]
pub struct PeriodParameters {
    #[wire(
        domain = Numeric,
        doc = "Unsigned offset in clock ticks (au_cpb_removal_delay_length_minus1 + 1 bits) adjusting CPB removal delays after an IRAP picture."
    )]
    pub cpb_delay_offset: Option<u32>,
    #[wire(
        domain = Numeric,
        doc = "Clock-tick offset adjusting the DPB output time of the associated CRA or BLA picture when its leading RASL pictures are absent."
    )]
    pub dpb_delay_offset: Option<u32>,
    #[wire(
        domain = Flag,
        doc = "After the first picture, selects the previous buffering period (0) or the preceding non-discardable picture (1) as the nominal CPB removal time reference."
    )]
    pub concatenation_flag: bool,
    #[wire(
        domain = Numeric,
        doc = "CPB removal delay increment in clock ticks minus one, measured from the preceding non-discardable picture for splicing."
    )]
    pub au_cpb_removal_delay_delta_minus1: u32,
    #[wire(
        domain = Structure,
        doc = "Initial NAL HRD CPB removal delay and offset entries (plus alternate pair when IRAP or sub-picture HRD applies), indexed by SchedSelIdx."
    )]
    pub nal_cpb: Vec<NalCpb>,
    #[wire(
        domain = Structure,
        doc = "Initial VCL HRD CPB removal delay and offset entries (plus alternate pair when IRAP or sub-picture HRD applies), indexed by SchedSelIdx."
    )]
    pub vcl_cpb: Vec<VclCpb>,
    #[wire(
        domain = Flag,
        doc = "Optional trailing flag (when more payload bits remain) selecting alternate (1) vs default (0) initial CPB parameters."
    )]
    pub use_alt_cpb_params_flag: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex D.2", semantics = "Annex D.3")]
pub struct NalCpb {
    #[wire(
        domain = Numeric,
        doc = "Nonzero default initial NAL CPB removal delay in 90 kHz ticks (initial_cpb_removal_delay_length_minus1 + 1 bits) for this schedule."
    )]
    pub nal_initial_cpb_removal_delay: u32,
    #[wire(
        domain = Numeric,
        doc = "Default initial NAL CPB removal delay offset in 90 kHz ticks (initial_cpb_removal_delay_length_minus1 + 1 bits) for this schedule."
    )]
    pub nal_initial_cpb_removal_offset: u32,
    #[wire(
        domain = Numeric,
        doc = "Nonzero alternate initial NAL CPB removal delay in 90 kHz ticks (initial_cpb_removal_delay_length_minus1 + 1 bits) when IRAP or sub-picture HRD applies."
    )]
    pub nal_initial_alt_cpb_removal_delay: Option<u32>,
    #[wire(
        domain = Numeric,
        doc = "Alternate initial NAL CPB removal delay offset in 90 kHz ticks (initial_cpb_removal_delay_length_minus1 + 1 bits) when IRAP or sub-picture HRD applies."
    )]
    pub nal_initial_alt_cpb_removal_offset: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex D.2", semantics = "Annex D.3")]
pub struct VclCpb {
    #[wire(
        domain = Numeric,
        doc = "Nonzero default initial VCL CPB removal delay in 90 kHz ticks (initial_cpb_removal_delay_length_minus1 + 1 bits) for this schedule."
    )]
    pub vcl_initial_cpb_removal_delay: u32,
    #[wire(
        domain = Numeric,
        doc = "Default initial VCL CPB removal delay offset in 90 kHz ticks (initial_cpb_removal_delay_length_minus1 + 1 bits) for this schedule."
    )]
    pub vcl_initial_cpb_removal_offset: u32,
    #[wire(
        domain = Numeric,
        doc = "Nonzero alternate initial VCL CPB removal delay in 90 kHz ticks (initial_cpb_removal_delay_length_minus1 + 1 bits) when IRAP or sub-picture HRD applies."
    )]
    pub vcl_initial_alt_cpb_removal_delay: Option<u32>,
    #[wire(
        domain = Numeric,
        doc = "Alternate initial VCL CPB removal delay offset in 90 kHz ticks (initial_cpb_removal_delay_length_minus1 + 1 bits) when IRAP or sub-picture HRD applies."
    )]
    pub vcl_initial_alt_cpb_removal_offset: Option<u32>,
}

wire_codec::value_table! {
    PictureStructure, "hevc.pic_struct", media_standards::H265_V10, "Table D.2",
    [
        (Exact(0), Assigned, "Frame", "Display a progressive frame."),
        (Exact(1), Assigned, "Top field", "Display a single top field."),
        (Exact(2), Assigned, "Bottom field", "Display a single bottom field."),
        (Exact(3), Assigned, "Top, bottom", "Display the two fields of a frame, top first."),
        (Exact(4), Assigned, "Bottom, top", "Display the two fields of a frame, bottom first."),
        (Exact(5), Assigned, "Top, bottom, top", "Display the top field first and repeat it after the bottom field."),
        (Exact(6), Assigned, "Bottom, top, bottom", "Display the bottom field first and repeat it after the top field."),
        (Exact(7), Assigned, "Frame doubling", "Display a frame twice at a fixed picture rate."),
        (Exact(8), Assigned, "Frame tripling", "Display a frame three times at a fixed picture rate."),
        (Exact(9), Assigned, "Top with previous bottom", "Pair this top field with the preceding bottom field in output order."),
        (Exact(10), Assigned, "Bottom with previous top", "Pair this bottom field with the preceding top field in output order."),
        (Exact(11), Assigned, "Top with next bottom", "Pair this top field with the following bottom field in output order."),
        (Exact(12), Assigned, "Bottom with next top", "Pair this bottom field with the following top field in output order."),
        (Range(13, 15), Reserved, "Reserved", "Reserved for future display structures."),
    ]
}

wire_codec::value_table! {
    SourceScanType, "hevc.source_scan_type", media_standards::H265_V10, "Annex D.3.3",
    [
        (Exact(0), Assigned, "Interlaced", "The source picture was scanned as fields."),
        (Exact(1), Assigned, "Progressive", "The source picture was scanned as a frame."),
        (Exact(2), Unspecified, "Unspecified", "The source scan type is unknown or unspecified."),
        (Exact(3), Reserved, "Reserved", "Reserved for future use and interpreted as unspecified."),
    ]
}

#[derive(Default, Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex D.2", semantics = "Annex D.3")]
#[wire_transient(
    num_decoding_units_minus1,
    domain = Numeric,
    doc = "Number of decoding units in the access unit minus 1 (bounded by picture CTB count), present when sub-picture CPB info is in pic_timing."
)]
#[wire_transient(
    du_common_cpb_removal_delay_flag,
    domain = Flag,
    doc = "Selects a single shared decoding-unit CPB removal delay increment (1) vs per-decoding-unit increments (0)."
)]
pub struct PictureTiming {
    #[wire(
        values = PictureStructure,
        doc = "Four-bit display structure code for a frame, fields or repeated display, present when frame_field_info_present_flag is set."
    )]
    pub pic_struct: Option<u8>,
    #[wire(
        values = SourceScanType,
        doc = "Source scan format, present when frame_field_info_present_flag is set. It describes the source independently of the requested display order."
    )]
    pub source_scan_type: Option<u8>,
    #[wire(
        domain = Flag,
        doc = "Indicates whether the picture duplicates the previous picture in output order, present when frame_field_info_present_flag is 1."
    )]
    pub duplicate_flag: Option<bool>,
    #[wire(
        domain = Numeric,
        doc = "Access-unit CPB removal delay minus 1 in clock ticks (au_cpb_removal_delay_length_minus1 + 1 bits) from the buffering period."
    )]
    pub au_cpb_removal_delay_minus1: Option<u32>,
    #[wire(
        domain = Numeric,
        doc = "DPB output delay in clock ticks (dpb_output_delay_length_minus1 + 1 bits) after CPB removal of the access unit."
    )]
    pub pic_dpb_output_delay: Option<u32>,
    #[wire(
        domain = Numeric,
        doc = "DPB output delay in clock sub-ticks (dpb_output_delay_du_length_minus1 + 1 bits) when sub-picture HRD parameters are present."
    )]
    pub pic_dpb_output_du_delay: Option<u32>,
    #[wire(
        domain = Numeric,
        doc = "Shared decoding-unit CPB removal delay increment minus 1 in clock sub-ticks (du_cpb_removal_delay_increment_length_minus1 + 1 bits)."
    )]
    pub du_common_cpb_removal_delay_increment_minus1: Option<u32>,
    #[wire(
        domain = Structure,
        doc = "Per-decoding-unit NALU count and optional CPB removal delay increment (omitted for the last unit or with common delay), indexed by decoding unit."
    )]
    pub decoding_unit: Vec<PictureDecodingUnit>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex D.2", semantics = "Annex D.3")]
pub struct PictureDecodingUnit {
    #[wire(domain = Numeric, doc = "Number of NAL units belonging to this decoding unit minus 1.")]
    pub num_nalus_in_du_minus1: u32,
    #[wire(
        domain = Numeric,
        doc = "CPB removal delay increment minus 1 in clock sub-ticks (du_cpb_removal_delay_increment_length_minus1 + 1 bits) to the next decoding unit, present on non-final units when common delay is 0."
    )]
    pub du_cpb_removal_delay_increment_minus1: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex D.2", semantics = "Annex D.3")]
pub struct RecoveryPoint {
    #[wire(
        domain = Numeric,
        doc = "Signed POC offset to the recovery point picture in output order, bounded by the active SPS POC LSB range (or 16-bit signed range when unknown)."
    )]
    pub recovery_poc_cnt: i32,
    #[wire(
        domain = Flag,
        doc = "Indicates whether pictures from the recovery point onward exactly match (1) or approximate (0) decoding from an earlier IRAP."
    )]
    pub exact_match_flag: bool,
    #[wire(
        domain = Flag,
        doc = "Indicates a broken bitstream link at this access unit (1), warning that pictures before the recovery point may contain artifacts."
    )]
    pub broken_link_flag: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex D.2", semantics = "Annex D.3")]
#[wire_transient(
    num_sps_ids_minus1,
    domain = Numeric,
    doc = "Number of active_sps entries minus 1 (0..15). A value of 0 uniquely selects the base-layer SPS for following SEIs in this NAL."
)]
pub struct ActiveParameterSets {
    #[wire(
        domain = Identifier,
        doc = "4-bit active VPS ID (0..15) for the coded video sequence containing this SEI message."
    )]
    pub active_video_parameter_set_id: u8,
    #[wire(
        domain = Flag,
        doc = "Indicates whether all parameter sets needed by the CVS are contained within the CVS (1) or may reside outside it (0)."
    )]
    pub self_contained_cvs_flag: bool,
    #[wire(
        domain = Flag,
        doc = "Indicates that no VPS, SPS, or PPS parameter sets are updated within the CVS (1)."
    )]
    pub no_parameter_set_update_flag: bool,
    #[wire(
        domain = Structure,
        doc = "Indexed entry carrying one active_seq_parameter_set_id, from 0 to num_sps_ids_minus1."
    )]
    pub active_sps: Vec<ActiveSequence>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex D.2", semantics = "Annex D.3")]
pub struct ActiveSequence {
    #[wire(
        domain = Identifier,
        doc = "Active SPS ID (0..15) declared for the CVS, paired with active_video_parameter_set_id when a single entry is listed."
    )]
    pub active_seq_parameter_set_id: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex D.2", semantics = "Annex D.3")]
#[wire_transient(
    num_clock_ts,
    domain = Numeric,
    doc = "2-bit count (1..3, 0 invalid) of clock_timestamp slots in this time_code SEI message."
)]
#[wire_transient(
    clock_timestamp_flag,
    domain = Flag,
    doc = "Indicates whether time-code fields follow in this clock_timestamp slot (1) or the slot is omitted (0)."
)]
pub struct TimeCode {
    #[wire(
        domain = Structure,
        doc = "One clock timestamp slot (presence flag and optional time-code fields), indexed from 0 to num_clock_ts - 1."
    )]
    pub clock_timestamp: Vec<Option<ClockTimestamp>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex D.2", semantics = "Annex D.3")]
pub struct ClockTimestamp {
    #[wire(
        domain = Flag,
        doc = "Indicates whether n_frames counts fields (1) or frames (0) in the clock timestamp calculation."
    )]
    pub units_field_based_flag: bool,
    #[wire(domain = Structure, doc = "Clock counting method, frame count and full or partial wall-clock components.")]
    pub time: ClockTime,
    #[wire(
        domain = Numeric,
        doc = "5-bit bit width (0..31) of the following signed time_offset_value field. 0 omits time_offset_value."
    )]
    pub time_offset_length: u8,
    #[wire(
        domain = Numeric,
        doc = "Signed offset in units of 1/vui_time_scale seconds, encoded in two's complement when time_offset_length is nonzero."
    )]
    pub time_offset_value: Option<i32>,
}

// Only compare the syntax and bounds consumed by pic_timing(). The HRD
// clock divisor gives delays their units but never changes their encoding.
#[derive(Clone, Copy, PartialEq, Eq)]
struct TimingLayout {
    frame_info: bool,
    delays: Option<DelayLayout>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DelayLayout {
    au_bits: u32,
    dpb_bits: u32,
    dpb_delay_du_bits: Option<u32>,
    decoding_units: Option<DecodingUnitLayout>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DecodingUnitLayout {
    increment_bits: u32,
    max_units: u64,
}

impl TimingLayout {
    fn from_sps(sps: &SliceSps) -> Option<Self> {
        let vui = sps.vui.as_ref()?;
        let frame_info = vui.frame_field_info_present_flag;
        let delays = vui.sei_hrd().map(|hrd| {
            let d = hrd.delays;
            DelayLayout {
                au_bits: d.au_bits,
                dpb_bits: d.dpb_bits,
                dpb_delay_du_bits: d.sub_pic.map(|sub| sub.dpb_delay_du_bits),
                decoding_units: d.sub_pic.filter(|sub| sub.in_pic_timing).map(|sub| {
                    DecodingUnitLayout {
                        increment_bits: sub.du_increment_bits,
                        max_units: sps.pic_size_in_ctbs,
                    }
                }),
            }
        });
        (frame_info || delays.is_some()).then_some(Self { frame_info, delays })
    }
}

// An SPS may have been advertised without ever being activated. Do not use
// insertion order or SPS ID to guess which syntax a picture timing SEI uses.
fn common<T: Eq>(sets: &HevcParameterSets, select: impl Fn(&SliceSps) -> T) -> Option<T> {
    let mut values = sets.sequences().map(select);
    let first = values.next()?;
    values.all(|value| value == first).then_some(first)
}

/// Decode one escaped prefix SEI NAL body (without the HEVC header).
pub fn decode(ebsp: &[u8], sets: &HevcParameterSets) -> Result<Sei<Payload>, SeiError> {
    codec_h26x::decode_sei_with(ebsp, decoder(sets))
}

pub fn inspect(ebsp: &[u8], sets: &HevcParameterSets) -> InspectReport<Sei<Payload>, SeiError> {
    codec_h26x::inspect_sei_with(
        ebsp,
        &[(129, "active_parameter_sets"), (136, "time_code")],
        decoder(sets),
    )
}

fn decoder(
    sets: &HevcParameterSets,
) -> impl FnMut(&mut SeiReader<'_>, SeiPayload) -> WireCodecResult<SeiSyntax<Payload>> + '_ {
    let mut timing = common(sets, TimingLayout::from_sps).flatten();
    let mut poc_bits = common(sets, |sps| sps.poc_lsb_bits);
    // Bound total retained CPB and decoding-unit entries within this NAL.
    let mut unit_budget = 4096;
    move |b, message| {
        let payload = match message.kind {
            0 => {
                timing = None;
                poc_bits = None;
                let id = ue(b, BufferingPeriod::F.bp_seq_parameter_set_id, 15)? as u8;
                let mut period = BufferingPeriod {
                    bp_seq_parameter_set_id: id,
                    parameters: None,
                };
                let selected = sets.sequences().find(|s| s.sps.sps_id.get() == id);
                let Some((sps, hrd)) =
                    selected.and_then(|sps| Some((sps, sps.vui.as_ref()?.sei_hrd()?)))
                else {
                    return Ok(SeiSyntax::Prefix(Payload::BufferingPeriod(period)));
                };
                let schedules = u64::from(hrd.cpb_count)
                    * (u64::from(hrd.nal_hrd_parameters_present_flag)
                        + u64::from(hrd.vcl_hrd_parameters_present_flag));
                if schedules > unit_budget {
                    return Err(WireCodecError::InvalidData(
                        "HEVC CPB inspection limit exceeded",
                    ));
                }
                unit_budget -= schedules;
                period.parameters = Some(buffering_period(b, hrd)?);
                timing = TimingLayout::from_sps(sps);
                poc_bits = Some(sps.poc_lsb_bits);
                Payload::BufferingPeriod(period)
            }
            1 => {
                let Some(layout) = timing else {
                    return Ok(SeiSyntax::Opaque);
                };
                Payload::PictureTiming(pic_timing(b, layout, &mut unit_budget)?)
            }
            6 => {
                let f = RecoveryPoint::F;
                // Without an SPS only the widest legal POC range applies.
                let limit = 1i64 << (poc_bits.unwrap_or(16) - 1);
                Payload::RecoveryPoint(RecoveryPoint {
                    recovery_poc_cnt: se(b, f.recovery_poc_cnt, -limit, limit - 1)? as i32,
                    exact_match_flag: b.bit(f.exact_match_flag)?,
                    broken_link_flag: b.bit(f.broken_link_flag)?,
                })
            }
            129 => {
                timing = None;
                poc_bits = None;
                let active = active_parameter_sets(b)?;
                // Multiple layers cannot be associated without layer_sps_idx.
                if let [only] = active.active_sps.as_slice()
                    && let Some(sps) = sets.sequences().find(|s| {
                        s.sps.sps_id.get() == only.active_seq_parameter_set_id
                            && s.sps.vps_id.get() == active.active_video_parameter_set_id
                    })
                {
                    timing = TimingLayout::from_sps(sps);
                    poc_bits = Some(sps.poc_lsb_bits);
                }
                Payload::ActiveParameterSets(active)
            }
            136 => Payload::TimeCode(time_code(b)?),
            _ => return Ok(SeiSyntax::Opaque),
        };
        Ok(SeiSyntax::Known(payload))
    }
}

fn active_parameter_sets(b: &mut SeiReader<'_>) -> WireCodecResult<ActiveParameterSets> {
    let f = ActiveParameterSets::F;
    let active_video_parameter_set_id = b.u8_bits(f.active_video_parameter_set_id, 4)?;
    let self_contained_cvs_flag = b.bit(f.self_contained_cvs_flag)?;
    let no_parameter_set_update_flag = b.bit(f.no_parameter_set_update_flag)?;
    let last = ue(b, f.num_sps_ids_minus1, 15)? as u32;
    let mut active_sps = Vec::with_capacity(last as usize + 1);
    for i in 0..=last {
        active_sps.push(b.scope_indexed(f.active_sps, i, |b| -> WireCodecResult<_> {
            Ok(ActiveSequence {
                active_seq_parameter_set_id: ue(
                    b,
                    ActiveSequence::F.active_seq_parameter_set_id,
                    15,
                )? as u8,
            })
        })?);
    }
    Ok(ActiveParameterSets {
        active_video_parameter_set_id,
        self_contained_cvs_flag,
        no_parameter_set_update_flag,
        active_sps,
    })
}

fn bounded(b: &mut SeiReader<'_>, field: FieldSpec, width: u32, max: u64) -> WireCodecResult<u8> {
    b.try_map_bits(field, width, |v| {
        (v <= max)
            .then_some(v as u8)
            .ok_or(WireCodecError::InvalidData("HEVC SEI field out of range"))
    })
}

fn time_code(b: &mut SeiReader<'_>) -> WireCodecResult<TimeCode> {
    let f = TimeCode::F;
    let count = b.try_map_bits(f.num_clock_ts, 2, |n| {
        (n != 0)
            .then_some(n as u32)
            .ok_or(WireCodecError::InvalidData("zero HEVC clock count"))
    })?;
    let mut clock_timestamp = Vec::with_capacity(count as usize);
    for i in 0..count {
        clock_timestamp.push(
            b.scope_indexed(f.clock_timestamp, i, |b| -> WireCodecResult<_> {
                if !b.bit(f.clock_timestamp_flag)? {
                    return Ok(None);
                }
                let entry = ClockTimestamp::F;
                let units_field_based_flag = b.bit(entry.units_field_based_flag)?;
                let time = ClockTime::read_hevc(b)?;
                let time_offset_length = b.u8_bits(entry.time_offset_length, 5)?;
                let time_offset_value = if time_offset_length > 0 {
                    Some(b.signed_bits(entry.time_offset_value, time_offset_length.into())? as i32)
                } else {
                    None
                };
                Ok(Some(ClockTimestamp {
                    units_field_based_flag,
                    time,
                    time_offset_length,
                    time_offset_value,
                }))
            })?,
        );
    }
    Ok(TimeCode { clock_timestamp })
}

fn nonzero_delay(b: &mut SeiReader<'_>, field: FieldSpec, width: u32) -> WireCodecResult<u32> {
    b.try_map_bits(field, width, |n| {
        (n != 0)
            .then_some(n as u32)
            .ok_or(WireCodecError::InvalidData(
                "zero initial CPB removal delay",
            ))
    })
}

fn buffering_period(b: &mut SeiReader<'_>, hrd: SeiHrd) -> WireCodecResult<PeriodParameters> {
    let f = PeriodParameters::F;
    let sub_pic = hrd.delays.sub_pic.is_some();
    let irap = !sub_pic && b.bit(f.irap_cpb_params_present_flag)?;
    let (cpb_delay_offset, dpb_delay_offset) = if irap {
        (
            Some(b.u32_bits(f.cpb_delay_offset, hrd.delays.au_bits)?),
            Some(b.u32_bits(f.dpb_delay_offset, hrd.delays.dpb_bits)?),
        )
    } else {
        (None, None)
    };
    let concatenation_flag = b.bit(f.concatenation_flag)?;
    let au_cpb_removal_delay_delta_minus1 =
        b.u32_bits(f.au_cpb_removal_delay_delta_minus1, hrd.delays.au_bits)?;
    let alt = irap || sub_pic;
    let width = hrd.initial_bits;
    let nal_cpb = if hrd.nal_hrd_parameters_present_flag {
        let entry = NalCpb::F;
        (0..hrd.cpb_count)
            .map(|i| {
                b.scope_indexed(f.nal_cpb, i, |b| -> WireCodecResult<_> {
                    Ok(NalCpb {
                        nal_initial_cpb_removal_delay: nonzero_delay(
                            b,
                            entry.nal_initial_cpb_removal_delay,
                            width,
                        )?,
                        nal_initial_cpb_removal_offset: b
                            .u32_bits(entry.nal_initial_cpb_removal_offset, width)?,
                        nal_initial_alt_cpb_removal_delay: alt
                            .then(|| {
                                nonzero_delay(b, entry.nal_initial_alt_cpb_removal_delay, width)
                            })
                            .transpose()?,
                        nal_initial_alt_cpb_removal_offset: alt
                            .then(|| b.u32_bits(entry.nal_initial_alt_cpb_removal_offset, width))
                            .transpose()?,
                    })
                })
            })
            .collect::<WireCodecResult<Vec<_>>>()?
    } else {
        Vec::new()
    };
    let vcl_cpb = if hrd.vcl_hrd_parameters_present_flag {
        let entry = VclCpb::F;
        (0..hrd.cpb_count)
            .map(|i| {
                b.scope_indexed(f.vcl_cpb, i, |b| -> WireCodecResult<_> {
                    Ok(VclCpb {
                        vcl_initial_cpb_removal_delay: nonzero_delay(
                            b,
                            entry.vcl_initial_cpb_removal_delay,
                            width,
                        )?,
                        vcl_initial_cpb_removal_offset: b
                            .u32_bits(entry.vcl_initial_cpb_removal_offset, width)?,
                        vcl_initial_alt_cpb_removal_delay: alt
                            .then(|| {
                                nonzero_delay(b, entry.vcl_initial_alt_cpb_removal_delay, width)
                            })
                            .transpose()?,
                        vcl_initial_alt_cpb_removal_offset: alt
                            .then(|| b.u32_bits(entry.vcl_initial_alt_cpb_removal_offset, width))
                            .transpose()?,
                    })
                })
            })
            .collect::<WireCodecResult<Vec<_>>>()?
    } else {
        Vec::new()
    };
    let use_alt_cpb_params_flag = b
        .more_rbsp_data()
        .then(|| b.bit(f.use_alt_cpb_params_flag))
        .transpose()?;
    Ok(PeriodParameters {
        cpb_delay_offset,
        dpb_delay_offset,
        concatenation_flag,
        au_cpb_removal_delay_delta_minus1,
        nal_cpb,
        vcl_cpb,
        use_alt_cpb_params_flag,
    })
}

fn pic_timing(
    b: &mut SeiReader<'_>,
    layout: TimingLayout,
    unit_budget: &mut u64,
) -> WireCodecResult<PictureTiming> {
    let f = PictureTiming::F;
    let mut out = PictureTiming::default();
    if layout.frame_info {
        out.pic_struct = Some(bounded(b, f.pic_struct, 4, 12)?);
        out.source_scan_type = Some(bounded(b, f.source_scan_type, 2, 2)?);
        out.duplicate_flag = Some(b.bit(f.duplicate_flag)?);
    }
    let Some(delays) = layout.delays else {
        return Ok(out);
    };
    out.au_cpb_removal_delay_minus1 =
        Some(b.u32_bits(f.au_cpb_removal_delay_minus1, delays.au_bits)?);
    out.pic_dpb_output_delay = Some(b.u32_bits(f.pic_dpb_output_delay, delays.dpb_bits)?);
    if let Some(bits) = delays.dpb_delay_du_bits {
        out.pic_dpb_output_du_delay = Some(b.u32_bits(f.pic_dpb_output_du_delay, bits)?);
    }
    if let Some(units) = delays.decoding_units {
        let last = b.try_map_ue(f.num_decoding_units_minus1, |v| {
            if v >= units.max_units || v >= *unit_budget {
                return Err(WireCodecError::InvalidData(
                    "HEVC decoding unit count exceeds picture or inspection limit",
                ));
            }
            Ok(v as u32)
        })?;
        *unit_budget -= u64::from(last) + 1;
        let common_delay = b.bit(f.du_common_cpb_removal_delay_flag)?;
        if common_delay {
            out.du_common_cpb_removal_delay_increment_minus1 = Some(b.u32_bits(
                f.du_common_cpb_removal_delay_increment_minus1,
                units.increment_bits,
            )?);
        }
        let entry = PictureDecodingUnit::F;
        for i in 0..=last {
            out.decoding_unit.push(b.scope_indexed(
                f.decoding_unit,
                i,
                |b| -> WireCodecResult<_> {
                    let num_nalus_in_du_minus1 =
                        ue(b, entry.num_nalus_in_du_minus1, u64::from(u32::MAX) - 1)? as u32;
                    let du_cpb_removal_delay_increment_minus1 = if !common_delay && i < last {
                        Some(b.u32_bits(
                            entry.du_cpb_removal_delay_increment_minus1,
                            units.increment_bits,
                        )?)
                    } else {
                        None
                    };
                    Ok(PictureDecodingUnit {
                        num_nalus_in_du_minus1,
                        du_cpb_removal_delay_increment_minus1,
                    })
                },
            )?);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use codec_h26x::SeiData;
    use wire_codec::SyntaxTree;
    use wire_codec::{
        BitPos, BitWrite, MsbBitWriter, NodeStatus, SyntaxNode, SyntaxValue, WireInspect,
        WireInspectWith, ebsp::rbsp_vec_to_ebsp_bytes,
    };

    use super::*;
    use crate::{
        nalu::HevcNalUnit,
        ptl::{HevcProfileTierLevel, HevcRbspProfileTierLevel, HevcSubLayer},
        vui::SubPicture,
    };

    fn field<'a>(tree: &'a SyntaxTree, path: &str) -> &'a SyntaxNode {
        tree.find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path} in {tree}"))
    }

    const SUB_PIC: SubPicture = SubPicture {
        tick_divisor_minus2: 2,
        du_increment_bits: 3,
        in_pic_timing: true,
        dpb_delay_du_bits: 4,
    };

    fn sps(id: u64, au_bits: u64, count_minus1: u64) -> Bytes {
        sps_with_sub_pic(id, au_bits, count_minus1, 64, SUB_PIC)
    }

    // Two temporal layers. The first has two schedules per HRD, the second
    // infers one from low_delay_hrd_flag.
    fn sps_with_sub_pic(
        id: u64,
        au_bits: u64,
        count_minus1: u64,
        width: u64,
        sub: SubPicture,
    ) -> Bytes {
        let mut b = MsbBitWriter::new();
        b.write_bits(8, 3).unwrap(); // VPS 0, two temporal layers, nested
        HevcRbspProfileTierLevel::try_new(
            HevcProfileTierLevel::default(),
            vec![HevcSubLayer::default()],
        )
        .unwrap()
        .write_rbsp(&mut b);
        for value in [id, 1, width, 64] {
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
        b.write_bits(9, 0b000000101).unwrap(); // frame info, no default display window, timing
        b.write_bits(32, 1001).unwrap();
        b.write_bits(32, 30000).unwrap();
        b.write_bits(2, 1).unwrap(); // no POC timing, HRD present
        b.write_bits(3, 7).unwrap(); // NAL and VCL HRD, sub-picture
        b.write_bits(8, u64::from(sub.tick_divisor_minus2)).unwrap();
        b.write_bits(5, u64::from(sub.du_increment_bits - 1))
            .unwrap();
        b.write_bit(sub.in_pic_timing);
        b.write_bits(5, u64::from(sub.dpb_delay_du_bits - 1))
            .unwrap();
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

    fn body(messages: &[(u8, &[u8])]) -> Vec<u8> {
        let mut body = Vec::new();
        for &(kind, payload) in messages {
            body.extend([kind, payload.len() as u8]);
            body.extend_from_slice(payload);
        }
        body.push(0x80);
        rbsp_vec_to_ebsp_bytes(body).to_vec()
    }

    fn prefix(sets: &HevcParameterSets, messages: &[(u8, &[u8])]) -> SyntaxTree {
        let bytes = body(messages);
        let mut raw = vec![0x4e, 1];
        raw.extend_from_slice(&bytes);
        let traced = inspect(&bytes, sets);
        let plain = decode(&bytes, sets);
        match (plain, traced.parsed) {
            (Ok(a), Ok(b)) => assert_eq!(a, b),
            (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string()),
            other => panic!("inconsistent prefix parsing: {other:?}"),
        }
        HevcNalUnit::inspect_slice_with(&raw, sets).tree
    }

    #[test]
    fn vui_traces_both_hrds_and_bounds_schedule_counts() {
        let bytes = sps(0, 8, 1);
        let mut sets = HevcParameterSets::default();
        assert!(sets.observe_bytes(bytes.clone()));
        let vui = sets.vui(crate::params::HevcSpsId::ZERO).unwrap();
        let hrd = vui
            .timing
            .as_ref()
            .unwrap()
            .hrd_parameters
            .as_ref()
            .unwrap();
        assert_eq!(vui.sei_hrd().unwrap().cpb_count, 2);
        assert_eq!(hrd.sub_layer.len(), 2);
        assert_eq!(
            hrd.common
                .unwrap()
                .delays
                .sub_pic
                .unwrap()
                .tick_divisor_minus2,
            2
        );
        assert_eq!(
            hrd.sub_layer[0].vcl_sub_layer_hrd_parameters[1]
                .decoding_unit
                .unwrap()
                .bit_rate_du_value_minus1,
            1
        );
        assert_eq!(hrd.sub_layer[1].nal_sub_layer_hrd_parameters.len(), 1);
        assert!(hrd.sub_layer[1].nal_sub_layer_hrd_parameters[0].cbr_flag);
        assert_eq!(hrd.sub_layer[1].low_delay_hrd_flag, Some(true));
        let tree = HevcNalUnit::inspect_bytes(bytes).tree;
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
    fn picture_timing_ignores_the_clock_divisor_and_inactive_du_fields() {
        let pt = picture(1, false);
        for in_pic_timing in [true, false] {
            let mut sets = HevcParameterSets::default();
            for id in [0u8, 1] {
                // A different DU increment width and CTB bound matter only
                // when the decoding-unit table is present in this SEI.
                let inactive = !in_pic_timing && id == 1;
                let sub = SubPicture {
                    tick_divisor_minus2: 2 + id,
                    du_increment_bits: if inactive { 5 } else { 3 },
                    in_pic_timing,
                    ..SUB_PIC
                };
                let width = if inactive { 96 } else { 64 };
                assert!(sets.observe_bytes(sps_with_sub_pic(id.into(), 8, 1, width, sub)));
                let vui = sets
                    .vui(crate::params::HevcSpsId::try_new(id).unwrap())
                    .unwrap();
                assert_eq!(vui.sei_hrd().unwrap().delays.sub_pic, Some(sub));
            }
            // 7 frame-info bits and 8 + 5 + 4 delay bits precede the DU table.
            let payload = if in_pic_timing { &pt[..] } else { &pt[..3] };
            let raw = body(&[(1, payload)]);
            let parsed = decode(&raw, &sets).unwrap();
            let report = inspect(&raw, &sets);
            assert_eq!(report.parsed.unwrap(), parsed);
            assert!(report.tree.diagnostics.is_empty(), "{}", report.tree);
            let SeiData::Codec(Payload::PictureTiming(timing)) = &parsed.messages[0].data else {
                panic!("identical picture timing syntax must be decoded")
            };
            assert_eq!(timing.pic_dpb_output_du_delay, Some(9));
            assert_eq!(
                timing.decoding_unit.len(),
                if in_pic_timing { 2 } else { 0 }
            );
            let delay = field(&report.tree, "pic_dpb_output_du_delay");
            assert_eq!(delay.value, SyntaxValue::UInt(9));
            assert_eq!(delay.span.start, BitPos::new(4, 4));
            assert_eq!(delay.span.effective_bits, 4);
            assert_eq!(
                report.tree.node_at_bit(BitPos::new(4, 7)),
                wire_codec::BitHit::Node(delay.id)
            );
        }
    }

    #[test]
    fn picture_timing_stays_opaque_for_ambiguous_du_syntax_or_bounds() {
        let raw = body(&[(1, &picture(1, false))]);
        let mut sets = HevcParameterSets::default();
        assert!(sets.observe_bytes(sps(0, 8, 1)));
        for (width, sub) in [
            (
                64,
                SubPicture {
                    du_increment_bits: 5,
                    ..SUB_PIC
                },
            ),
            (
                64,
                SubPicture {
                    dpb_delay_du_bits: 5,
                    ..SUB_PIC
                },
            ),
            (
                64,
                SubPicture {
                    in_pic_timing: false,
                    ..SUB_PIC
                },
            ),
            (96, SUB_PIC),
        ] {
            assert!(sets.observe_bytes(sps_with_sub_pic(1, 8, 1, width, sub)));
            let parsed = decode(&raw, &sets).unwrap();
            let report = inspect(&raw, &sets);
            assert_eq!(report.parsed.unwrap(), parsed);
            assert!(matches!(parsed.messages[0].data, SeiData::Opaque));
            assert_eq!(parsed.messages[0].interpreted_bits, 0);
            assert!(report.tree.find_by_path("payload_bytes").is_some());
            assert!(
                report
                    .tree
                    .find_by_path("pic_dpb_output_du_delay")
                    .is_none()
            );
        }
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
        let period = bp.into_vec();
        let common = picture(1, true);
        let messages = [(0, period.as_slice()), (1, &common)];
        let parsed = decode(&body(&messages), &sets).unwrap();
        let SeiData::Codec(Payload::BufferingPeriod(bp)) = &parsed.messages[0].data else {
            panic!()
        };
        assert_eq!(bp.bp_seq_parameter_set_id, 1);
        let cpb = bp.parameters.as_ref().unwrap();
        assert_eq!(cpb.nal_cpb.len(), 2);
        assert_eq!(cpb.nal_cpb[1].nal_initial_alt_cpb_removal_delay, Some(7));
        assert_eq!(cpb.vcl_cpb[1].vcl_initial_alt_cpb_removal_offset, Some(16));
        assert_eq!(cpb.use_alt_cpb_params_flag, Some(true));
        let SeiData::Codec(Payload::PictureTiming(timing)) = &parsed.messages[1].data else {
            panic!()
        };
        assert_eq!(timing.du_common_cpb_removal_delay_increment_minus1, Some(5));
        assert_eq!(timing.decoding_unit[1].num_nalus_in_du_minus1, 2);
        assert!(
            timing
                .decoding_unit
                .iter()
                .all(|du| du.du_cpb_removal_delay_increment_minus1.is_none())
        );
        let tree = prefix(&sets, &messages);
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
    fn timing_codes_use_the_display_structure_and_source_scan_tables() {
        use wire_codec::ValueStatus;

        let mut sets = HevcParameterSets::default();
        assert!(sets.observe_bytes(sps(0, 8, 1)));
        let mut payload = picture(1, false);
        let tree = prefix(&sets, &[(1, &payload)]);
        assert_eq!(
            field(&tree, "pic_struct").value_info().unwrap().label,
            "Bottom field"
        );
        assert_eq!(
            field(&tree, "source_scan_type").value_info().unwrap().label,
            "Progressive"
        );

        // Four bits of pic_struct followed by two bits of source_scan_type.
        payload[0] = (payload[0] & 3) | 0xc8;
        let tree = prefix(&sets, &[(1, &payload)]);
        assert_eq!(
            field(&tree, "pic_struct").value_info().unwrap().label,
            "Bottom with next top"
        );
        assert_eq!(
            field(&tree, "source_scan_type")
                .value_info()
                .unwrap()
                .status,
            ValueStatus::Unspecified
        );

        for (byte, name) in [
            (0xd0, "pic_struct"),
            (0xf0, "pic_struct"),
            (0x0c, "source_scan_type"),
        ] {
            let tree = prefix(&sets, &[(1, &[byte])]);
            let node = field(&tree, name);
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(node.value_info().unwrap().status, ValueStatus::Reserved);
        }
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
    fn active_sets_only_select_one_matching_sequence_within_the_same_prefix() {
        let mut sets = HevcParameterSets::default();
        assert!(sets.observe_bytes(sps(0, 7, 1)));
        assert!(sets.observe_bytes(sps(1, 8, 1)));
        let pt = picture(1, false);
        let selected = [0x0e, 0xa0]; // VPS 0, both flags, SPS 1
        let raw = body(&[(129, &selected), (1, &pt)]);
        let values = decode(&raw, &sets).unwrap();
        let SeiData::Codec(Payload::ActiveParameterSets(active)) = &values.messages[0].data else {
            panic!()
        };
        assert_eq!(active.active_sps[0].active_seq_parameter_set_id, 1);
        assert!(active.no_parameter_set_update_flag && active.self_contained_cvs_flag);
        let SeiData::Codec(Payload::PictureTiming(picture)) = &values.messages[1].data else {
            panic!()
        };
        assert_eq!(picture.du_common_cpb_removal_delay_increment_minus1, None);
        assert_eq!(
            picture.decoding_unit[0].du_cpb_removal_delay_increment_minus1,
            Some(6)
        );
        assert_eq!(
            picture.decoding_unit[1].du_cpb_removal_delay_increment_minus1,
            None
        );
        let tree = prefix(&sets, &[(129, &selected), (1, &pt)]);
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
        let raw = body(&[(136, &payload)]);
        let parsed = decode(&raw, &sets).unwrap();
        let SeiData::Codec(Payload::TimeCode(code)) = &parsed.messages[0].data else {
            panic!()
        };
        let [Some(first), None, Some(last)] = code.clock_timestamp.as_slice() else {
            panic!()
        };
        assert_eq!(first.time.n_frames, 300);
        assert_eq!(first.time.hours_value, Some(23));
        assert_eq!(first.time_offset_length, 7);
        assert_eq!(first.time_offset_value, Some(-9));
        assert_eq!(last.time.seconds_value, Some(12));
        assert_eq!(last.time_offset_value, None);
        for end in 0..raw.len() {
            let prefix = &raw[..end];
            let err = decode(prefix, &sets).unwrap_err();
            assert_eq!(
                err.to_string(),
                inspect(prefix, &sets).parsed.unwrap_err().to_string()
            );
        }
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
