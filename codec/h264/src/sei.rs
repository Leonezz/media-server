//! AVC-specific supplemental enhancement information (H.264 Annex D).
//! Payload boundaries and emulation prevention are handled by codec-h26x.

use codec_h26x::{ClockTime, Sei, SeiError, SeiPayload, SeiReader, SeiRemainder, SeiSyntax};
use wire_codec::{
    BitCursor, FieldSpec, InspectReport, WireCodecError, WireCodecResult, WireSchema,
};

use crate::{slice::AvcParameterSets, sps::Sps, vui::hrd_parameters::HrdParameters};

wire_codec::value_table! {
    PicStruct, "h264.pic_struct", media_standards::H264_V15, "Table D-1",
    [
        (Exact(0), Assigned, "Frame", "Display a progressive frame."),
        (Exact(1), Assigned, "Top field", "Display the top field alone."),
        (Exact(2), Assigned, "Bottom field", "Display the bottom field alone."),
        (Exact(3), Assigned, "Top, bottom", "Display the top field followed by the bottom field."),
        (Exact(4), Assigned, "Bottom, top", "Display the bottom field followed by the top field."),
        (Exact(5), Assigned, "Top, bottom, top", "Display both fields starting with the top field, then repeat the top field."),
        (Exact(6), Assigned, "Bottom, top, bottom", "Display both fields starting with the bottom field, then repeat the bottom field."),
        (Exact(7), Assigned, "Frame doubling", "Display the frame twice."),
        (Exact(8), Assigned, "Frame tripling", "Display the frame three times."),
        (Range(9, 15), Reserved, "Reserved", "Reserved display structures."),
    ]
}

wire_codec::value_table! {
    ClockScanType, "h264.ct_type", media_standards::H264_V15, "Table D-2",
    [
        (Exact(0), Assigned, "Progressive", "The original picture was scanned progressively."),
        (Exact(1), Assigned, "Interlaced", "The original picture was scanned as interlaced fields."),
        (Exact(2), Unspecified, "Unknown", "The scan of the original picture is unknown."),
        (Exact(3), Reserved, "Reserved", "Reserved source picture scan type."),
    ]
}

wire_codec::value_table! {
    ChangingSliceGroupIdc, "h264.changing_slice_group_idc", media_standards::H264_V15, "D.2.8",
    [
        (Exact(0), Assigned, "All macroblocks", "Decode all macroblocks during the changing slice group period for recovery."),
        (Exact(1), Assigned, "Slice group 0", "Decoding group 0 throughout the changing slice group period suffices for recovery."),
        (Exact(2), Assigned, "Slice group 1", "Decoding group 1 throughout the changing slice group period suffices for recovery."),
        (Exact(3), Forbidden, "Forbidden", "The recovery point permits only values 0 through 2."),
    ]
}

/// AVC-specific payload syntax. A missing SPS leaves a readable ID and
/// an opaque tail instead of guessing the HRD widths or schedule count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Payload {
    BufferingPeriod(BufferingPeriod),
    PictureTiming(PictureTiming),
    RecoveryPoint(RecoveryPoint),
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex D.1", semantics = "Annex D.2")]
pub struct BufferingPeriod {
    #[wire(
        domain = Identifier,
        doc = "Identifies the sequence parameter set (0 to 31) supplying HRD parameters for this buffering period."
    )]
    pub seq_parameter_set_id: u8,
    #[wire(
        domain = Structure,
        doc = "NAL HRD initial CPB removal delay entry, indexed by delivery schedule (SchedSelIdx)."
    )]
    pub nal_hrd: Option<Vec<InitialDelay>>,
    #[wire(
        domain = Structure,
        doc = "VCL HRD initial CPB removal delay entry, indexed by delivery schedule (SchedSelIdx)."
    )]
    pub vcl_hrd: Option<Vec<InitialDelay>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex D.1", semantics = "Annex D.2")]
pub struct InitialDelay {
    #[wire(
        domain = Numeric,
        doc = "Nonzero delay in 90 kHz ticks between initial CPB arrival and removal of the first access unit, with bit width from the active SPS HRD."
    )]
    pub initial_cpb_removal_delay: u32,
    #[wire(
        domain = Numeric,
        doc = "Initial CPB delivery time offset in 90 kHz ticks paired with initial_cpb_removal_delay, using the same SPS HRD bit width."
    )]
    pub initial_cpb_removal_delay_offset: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex D.1", semantics = "Annex D.2")]
#[wire_transient(
    clock_timestamp_flag,
    domain = Flag,
    doc = "Indicates whether timestamp fields follow in this clock_timestamp slot."
)]
pub struct PictureTiming {
    #[wire(
        domain = Numeric,
        doc = "Clock ticks after the preceding buffering-period access unit before removing this access unit from the CPB, with width from the active SPS HRD."
    )]
    pub cpb_removal_delay: Option<u32>,
    #[wire(
        domain = Numeric,
        doc = "Clock ticks between CPB removal and DPB output of the decoded picture, with width from the active SPS HRD."
    )]
    pub dpb_output_delay: Option<u32>,
    #[wire(
        values = PicStruct,
        doc = "Display structure (frame, field, or frame doubling/tripling, 0 to 8) that also selects how many clock_timestamp slots follow (1 to 3)."
    )]
    pub pic_struct: Option<u8>,
    #[wire(
        domain = Structure,
        doc = "Clock timestamp slot indexed by display output order within pic_struct, holding a presence flag and optional timestamp fields."
    )]
    pub clock_timestamp: Vec<Option<ClockTimestamp>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex D.1", semantics = "Annex D.2")]
pub struct ClockTimestamp {
    #[wire(
        values = ClockScanType,
        doc = "Source picture scan type, with 0 for progressive, 1 for interlaced and 2 for unknown."
    )]
    pub ct_type: u8,
    #[wire(
        domain = Flag,
        doc = "Selects field intervals (1) or frame intervals (0) for num_units_in_tick when computing the clock timestamp."
    )]
    pub nuit_field_based_flag: bool,
    #[wire(domain = Structure, doc = "Clock counting method, frame count and full or partial wall-clock components.")]
    pub time: ClockTime,
    #[wire(
        domain = Numeric,
        doc = "Signed clock offset in units of 1/time_scale, coded in time_offset_length bits (24 bits when HRD is absent, omitted when length is zero)."
    )]
    pub time_offset: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex D.1", semantics = "Annex D.2")]
pub struct RecoveryPoint {
    #[wire(
        domain = Numeric,
        doc = "Number of frame_num increments in decoding order after this access unit before decoded output reaches the recovery point."
    )]
    pub recovery_frame_cnt: u16,
    #[wire(
        domain = Flag,
        doc = "Indicates whether pictures from the recovery point onward match decoding from the start of the sequence bit-for-bit."
    )]
    pub exact_match_flag: bool,
    #[wire(
        domain = Flag,
        doc = "Indicates a broken link or splice at this access unit where pictures earlier in output order may be undecodable."
    )]
    pub broken_link_flag: bool,
    #[wire(
        values = ChangingSliceGroupIdc,
        doc = "Indicates slice-group coverage during gradual decoding refresh (0 for full picture, 1 or 2 for restricted slice-group recovery)."
    )]
    pub changing_slice_group_idc: u8,
}

const RECOVERY_POINT: u32 = 6;

/// Only the parts of the SPS that determine the layout of pic_timing().
/// Two different SPS IDs can legitimately encode the same timing syntax.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Timing {
    cpb_bits: u32,
    dpb_bits: u32,
    pic_struct: bool,
    time_offset_bits: u32,
}

impl Timing {
    fn from_sps(sps: &Sps) -> Option<Self> {
        let vui = sps.vui_parameters.as_ref()?;
        let pic_struct = vui.pic_struct_present_flag;
        let widths = |hrd: &HrdParameters| Self {
            cpb_bits: u32::from(hrd.cpb_removal_delay_length_minus1) + 1,
            dpb_bits: u32::from(hrd.dpb_output_delay_length_minus1) + 1,
            pic_struct,
            time_offset_bits: if pic_struct {
                hrd.time_offset_length.into()
            } else {
                0
            },
        };
        match (&vui.nal_hrd_parameters, &vui.vcl_hrd_parameters) {
            (Some(nal), Some(vcl)) if widths(nal) != widths(vcl) => None,
            (Some(hrd), _) | (_, Some(hrd)) => {
                let timing = widths(hrd);
                (timing.cpb_bits <= 32 && timing.dpb_bits <= 32 && timing.time_offset_bits <= 31)
                    .then_some(timing)
            }
            (None, None) => pic_struct.then_some(Self {
                cpb_bits: 0,
                dpb_bits: 0,
                pic_struct,
                // Inferred by Annex E when neither HRD is present.
                time_offset_bits: 24,
            }),
        }
    }

    fn common(sets: &AvcParameterSets) -> Option<Self> {
        let mut layouts = sets.sequences().map(Self::from_sps);
        let first = layouts.next()??;
        layouts.all(|layout| layout == Some(first)).then_some(first)
    }
}

/// Decode one escaped AVC SEI body with an optional parameter-set snapshot.
pub fn decode(ebsp: &[u8], sets: Option<&AvcParameterSets>) -> Result<Sei<Payload>, SeiError> {
    codec_h26x::decode_sei_with(ebsp, decoder(sets))
}

pub fn inspect(
    ebsp: &[u8],
    sets: Option<&AvcParameterSets>,
) -> InspectReport<Sei<Payload>, SeiError> {
    codec_h26x::inspect_sei_with(ebsp, &[], decoder(sets))
}

fn decoder(
    sets: Option<&AvcParameterSets>,
) -> impl FnMut(&mut SeiReader<'_>, SeiPayload) -> WireCodecResult<SeiSyntax<Payload>> + '_ {
    // An explicit buffering period selects an SPS only within this NAL.
    let mut timing = sets.and_then(Timing::common);
    move |b, message| {
        let value = match message.kind {
            0 => {
                timing = None;
                let id = b.try_map_ue(BufferingPeriod::F.seq_parameter_set_id, |v| {
                    if v <= 31 {
                        Ok(v as u8)
                    } else {
                        Err(WireCodecError::InvalidData("AVC SEI SPS ID exceeds 31"))
                    }
                })?;
                let mut period = BufferingPeriod {
                    seq_parameter_set_id: id,
                    nal_hrd: None,
                    vcl_hrd: None,
                };
                let Some(sps) = sets
                    .and_then(|sets| sets.sequences().find(|sps| sps.seq_parameter_set_id == id))
                else {
                    return Ok(SeiSyntax::Prefix(Payload::BufferingPeriod(period)));
                };
                if let Some(vui) = &sps.vui_parameters {
                    if let Some(hrd) = &vui.nal_hrd_parameters {
                        period.nal_hrd = Some(initial_delays(b, BufferingPeriod::F.nal_hrd, hrd)?);
                    }
                    if let Some(hrd) = &vui.vcl_hrd_parameters {
                        period.vcl_hrd = Some(initial_delays(b, BufferingPeriod::F.vcl_hrd, hrd)?);
                    }
                }
                timing = Timing::from_sps(sps);
                Payload::BufferingPeriod(period)
            }
            1 => {
                let Some(layout) = timing else {
                    return Ok(SeiSyntax::Opaque);
                };
                Payload::PictureTiming(pic_timing(b, layout)?)
            }
            RECOVERY_POINT => Payload::RecoveryPoint(recovery_point(b)?),
            _ => return Ok(SeiSyntax::Opaque),
        };
        Ok(SeiSyntax::Known(value))
    }
}

fn initial_delays(
    b: &mut SeiReader<'_>,
    scope: FieldSpec,
    hrd: &HrdParameters,
) -> WireCodecResult<Vec<InitialDelay>> {
    let width = u32::from(hrd.initial_cpb_removal_delay_length_minus1) + 1;
    // Each HRD has its own count and width. Callers can also construct
    // an avcC from public fields without going through the VUI reader.
    if !(1..=32).contains(&hrd.sched_sels.len()) || width > 32 {
        return Err(WireCodecError::InvalidData("invalid AVC HRD schedule"));
    }
    let f = InitialDelay::F;
    (0..hrd.sched_sels.len() as u32)
        .map(|i| {
            b.scope_indexed(scope, i, |b| {
                let initial_cpb_removal_delay =
                    b.try_map_bits(f.initial_cpb_removal_delay, width, |v| {
                        if v == 0 {
                            Err(WireCodecError::InvalidData(
                                "zero initial CPB removal delay",
                            ))
                        } else {
                            Ok(v as u32)
                        }
                    })?;
                Ok(InitialDelay {
                    initial_cpb_removal_delay,
                    initial_cpb_removal_delay_offset: b
                        .u32_bits(f.initial_cpb_removal_delay_offset, width)?,
                })
            })
        })
        .collect()
}

fn bounded(b: &mut SeiReader<'_>, field: FieldSpec, bits: u32, max: u64) -> WireCodecResult<u64> {
    b.try_map_bits(field, bits, |v| {
        if v <= max {
            Ok(v)
        } else {
            Err(WireCodecError::InvalidData("AVC SEI field out of range"))
        }
    })
}

fn pic_timing(b: &mut SeiReader<'_>, timing: Timing) -> WireCodecResult<PictureTiming> {
    let f = PictureTiming::F;
    let (cpb_removal_delay, dpb_output_delay) = if timing.cpb_bits != 0 {
        (
            Some(b.u32_bits(f.cpb_removal_delay, timing.cpb_bits)?),
            Some(b.u32_bits(f.dpb_output_delay, timing.dpb_bits)?),
        )
    } else {
        (None, None)
    };
    let mut clock_timestamp = Vec::new();
    let pic_struct = if timing.pic_struct {
        // Table D-1. Frame doubling and tripling carry two and three slots.
        let pic_struct = bounded(b, f.pic_struct, 4, 8)? as u8;
        let clocks = [1, 1, 1, 2, 2, 3, 3, 2, 3][pic_struct as usize];
        for i in 0..clocks {
            clock_timestamp.push(b.scope_indexed(f.clock_timestamp, i, |b| {
                b.bit(f.clock_timestamp_flag)?
                    .then(|| clock(b, timing.time_offset_bits))
                    .transpose()
            })?);
        }
        Some(pic_struct)
    } else {
        None
    };
    Ok(PictureTiming {
        cpb_removal_delay,
        dpb_output_delay,
        pic_struct,
        clock_timestamp,
    })
}

fn clock(b: &mut SeiReader<'_>, offset_bits: u32) -> WireCodecResult<ClockTimestamp> {
    let f = ClockTimestamp::F;
    Ok(ClockTimestamp {
        ct_type: bounded(b, f.ct_type, 2, 2)? as u8,
        nuit_field_based_flag: b.bit(f.nuit_field_based_flag)?,
        time: ClockTime::read_avc(b)?,
        time_offset: if offset_bits > 0 {
            Some(b.signed_bits(f.time_offset, offset_bits)? as i32)
        } else {
            None
        },
    })
}

fn recovery_point(b: &mut SeiReader<'_>) -> WireCodecResult<RecoveryPoint> {
    let f = RecoveryPoint::F;
    let recovery_frame_cnt = b.try_map_ue(f.recovery_frame_cnt, |v| {
        u16::try_from(v)
            .map_err(|_| WireCodecError::InvalidData("AVC recovery_frame_cnt exceeds 65535"))
    })?;
    Ok(RecoveryPoint {
        recovery_frame_cnt,
        exact_match_flag: b.bit(f.exact_match_flag)?,
        broken_link_flag: b.bit(f.broken_link_flag)?,
        changing_slice_group_idc: bounded(b, f.changing_slice_group_idc, 2, 2)? as u8,
    })
}

pub(crate) fn immediate_recovery<'a, S: Copy>(
    messages: impl Iterator<Item = (S, &'a [u8])>,
) -> Option<S> {
    let mut recovery = None;
    for (id, ebsp) in messages {
        let result = codec_h26x::visit_sei(ebsp, &mut || false, |b, message| {
            if message.kind != RECOVERY_POINT {
                return Ok(SeiRemainder::Opaque);
            }
            let point = recovery_point(b)?;
            if recovery
                .replace((id, point))
                .is_some_and(|(_, prev)| prev != point)
            {
                return Err(WireCodecError::InvalidData(
                    "conflicting AVC recovery points",
                ));
            }
            Ok(SeiRemainder::Extension)
        });
        result.ok()?;
    }
    let (source, point) = recovery?;
    (point.recovery_frame_cnt == 0 && point.changing_slice_group_idc == 0).then_some(source)
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use codec_h26x::SeiData;
    use wire_codec::SyntaxTree;
    use wire_codec::{
        BitPos, BitWrite, MsbBitWriter, NodeStatus, SyntaxNode, SyntaxValue, WireDecode,
        WireEncode, WireInspect, WireInspectWith, ebsp::rbsp_vec_to_ebsp_bytes,
    };

    use super::*;
    use crate::nalu::NalUnit;

    // libx264, 64x64 at 25 fps, 128 kb/s CBR, 256 kb VBV, pic-struct=1.
    // Expected field positions and values checked against FFmpeg trace_headers.
    const SPS: &[u8] = &[
        0x67, 0x64, 0, 9, 0xac, 0xd9, 0x44, 0x26, 0xc0, 0x44, 0, 0, 3, 0, 4, 0, 0, 3, 0, 0xc9,
        0xa3, 0x81, 0xf4, 0x0f, 0xb9, 0xb0, 0xc0, 0x3e, 0x24, 0x4b, 0x2c,
    ];
    const TIMING: &[u8] = &[6, 1, 4, 0, 0x10, 0xa0, 0x40, 0x80];

    fn node<'a>(tree: &'a SyntaxTree, name: &str) -> &'a SyntaxNode {
        tree.find_by_path(name)
            .unwrap_or_else(|| panic!("missing {name} in {tree}"))
    }

    fn sps() -> Sps {
        Sps::try_from(&NalUnit::decode_exact(SPS).unwrap()).unwrap()
    }

    fn inspect_payload(sps: &Sps, kind: u8, mut payload: MsbBitWriter) -> SyntaxTree {
        let mut sets = AvcParameterSets::default();
        assert!(sets.observe_bytes(NalUnit::from(sps).encode_to_bytes().unwrap()));
        if !payload.is_byte_aligned() {
            payload.write_rbsp_trailing_bits();
        }
        let bytes = payload.into_bytes();
        let mut rbsp = vec![kind, bytes.len() as u8];
        rbsp.extend(bytes);
        rbsp.push(0x80);
        let raw = rbsp_vec_to_ebsp_bytes(rbsp);
        let report = inspect(&raw, Some(&sets));
        assert_eq!(report.parsed.unwrap(), decode(&raw, Some(&sets)).unwrap());
        let tree = report.tree;
        assert!(tree.diagnostics.is_empty(), "{tree}");
        tree
    }

    #[test]
    fn typed_messages_preserve_opaque_context_and_recovery_fields() {
        let mut sets = AvcParameterSets::default();
        assert!(sets.observe_bytes(Bytes::from_static(SPS)));
        let bytes = [
            &[0, 6, 0x93, 0xc6, 0x78, 0x23, 0x28, 0xc0][..],
            &TIMING[1..TIMING.len() - 1],
            &[6, 1, 0x75, 0x80],
        ]
        .concat();
        let plain = decode(&bytes, Some(&sets)).unwrap();
        assert_eq!(plain, inspect(&bytes, Some(&sets)).parsed.unwrap());
        let SeiData::Codec(Payload::BufferingPeriod(period)) = &plain.messages[0].data else {
            panic!()
        };
        assert_eq!(
            period.nal_hrd.as_ref().unwrap()[0],
            InitialDelay {
                initial_cpb_removal_delay: 161999,
                initial_cpb_removal_delay_offset: 18001,
            }
        );
        assert!(period.vcl_hrd.is_none());
        let SeiData::Codec(Payload::PictureTiming(timing)) = &plain.messages[1].data else {
            panic!()
        };
        assert_eq!(timing.cpb_removal_delay, Some(2));
        assert_eq!(timing.dpb_output_delay, Some(10));
        assert_eq!(timing.clock_timestamp, [None]);
        let no_context = decode(&bytes, None).unwrap();
        assert_eq!(no_context.messages[0].interpreted_bits, 1);
        assert_eq!(no_context.messages[1].data, SeiData::Opaque);
        assert_eq!(
            no_context.messages[2].data,
            SeiData::Codec(Payload::RecoveryPoint(RecoveryPoint {
                recovery_frame_cnt: 2,
                exact_match_flag: true,
                broken_link_flag: false,
                changing_slice_group_idc: 2,
            }))
        );
        assert_eq!(plain.messages[2], no_context.messages[2]);
    }

    #[test]
    fn x264_hrd_selects_delay_widths_and_uses_nal_offsets() {
        let mut sets = AvcParameterSets::default();
        assert!(sets.observe_bytes(Bytes::from_static(SPS)));
        let period = [6, 0, 6, 0x93, 0xc6, 0x78, 0x23, 0x28, 0xc0, 0x80];
        let tree = NalUnit::inspect_slice_with(&period, &sets).tree;
        assert!(tree.diagnostics.is_empty(), "{tree}");
        let initial = node(&tree, "nal_hrd[0].initial_cpb_removal_delay");
        assert_eq!(initial.span.start, BitPos::new(3, 1));
        assert_eq!(initial.span.effective_bits, 20);
        assert_eq!(initial.value, SyntaxValue::UInt(161999));
        assert_eq!(
            node(&tree, "initial_cpb_removal_delay_offset").value,
            SyntaxValue::UInt(18001)
        );

        let tree = NalUnit::inspect_slice_with(TIMING, &sets).tree;
        assert!(tree.diagnostics.is_empty(), "{tree}");
        for (field, pos, width, value) in [
            ("cpb_removal_delay", BitPos::new(3, 0), 13, 2),
            ("dpb_output_delay", BitPos::new(4, 5), 7, 10),
            ("pic_struct", BitPos::new(5, 4), 4, 0),
        ] {
            let n = node(&tree, field);
            assert_eq!(n.span.start, pos);
            assert_eq!(n.span.effective_bits, width);
            assert_eq!(n.value, SyntaxValue::UInt(value));
        }
        assert_eq!(
            node(&tree, "clock_timestamp_flag").value,
            SyntaxValue::Bool(false)
        );
    }

    #[test]
    fn invalid_hrd_widths_do_not_supply_a_pic_timing_layout() {
        for i in 0..3 {
            let mut sps = sps();
            let hrd = sps
                .vui_parameters
                .as_mut()
                .unwrap()
                .nal_hrd_parameters
                .as_mut()
                .unwrap();
            match i {
                0 => hrd.cpb_removal_delay_length_minus1 = 32,
                1 => hrd.dpb_output_delay_length_minus1 = 32,
                _ => hrd.time_offset_length = 32,
            }
            assert!(Timing::from_sps(&sps).is_none());
        }
    }

    #[test]
    fn buffering_period_uses_each_hrd_schedule_independently() {
        let mut sps = sps();
        let vui = sps.vui_parameters.as_mut().unwrap();
        let nal = vui.nal_hrd_parameters.as_mut().unwrap();
        let mut vcl = nal.clone();
        nal.initial_cpb_removal_delay_length_minus1 = 3;
        nal.sched_sels.push(nal.sched_sels[0].clone());
        vcl.initial_cpb_removal_delay_length_minus1 = 5;
        vui.vcl_hrd_parameters = Some(vcl);
        let mut w = MsbBitWriter::new();
        w.write_ue(0).unwrap();
        w.write_bits(16, 0x1234).unwrap();
        w.write_bits(6, 35).unwrap();
        w.write_bits(6, 41).unwrap();
        let tree = inspect_payload(&sps, 0, w);
        for (field, value) in [
            ("nal_hrd[0].initial_cpb_removal_delay", 1),
            ("nal_hrd[1].initial_cpb_removal_delay_offset", 4),
            ("vcl_hrd[0].initial_cpb_removal_delay", 35),
            ("vcl_hrd[0].initial_cpb_removal_delay_offset", 41),
        ] {
            assert_eq!(node(&tree, field).value, SyntaxValue::UInt(value));
        }
    }

    #[test]
    fn ambiguous_timing_waits_for_explicit_selection_and_does_not_mutate_snapshot() {
        let mut sets = AvcParameterSets::default();
        assert!(sets.observe_bytes(Bytes::from_static(SPS)));
        // Explicitly naming missing SPS 1 must suppress the SPS 0 fallback.
        let missing = [6, 0, 1, 0x50, 1, 4, 0, 0x10, 0xa0, 0x40, 0x80];
        let unresolved = NalUnit::inspect_slice_with(&missing, &sets).tree;
        assert!(unresolved.diagnostics.is_empty(), "{unresolved}");
        assert_eq!(
            node(&unresolved, "seq_parameter_set_id").value,
            SyntaxValue::UInt(1)
        );
        assert_eq!(node(&unresolved, "payload_bits").span.effective_bits, 5);
        assert!(unresolved.find_by_path("cpb_removal_delay").is_none());

        let mut other = sps();
        other.seq_parameter_set_id = 1;
        assert!(sets.observe_bytes(NalUnit::from(&other).encode_to_bytes().unwrap()));
        let timing = NalUnit::inspect_slice_with(TIMING, &sets).tree;
        assert_eq!(
            node(&timing, "cpb_removal_delay").value,
            SyntaxValue::UInt(2)
        );
        other
            .vui_parameters
            .as_mut()
            .unwrap()
            .pic_struct_present_flag = false;
        assert!(sets.observe_bytes(NalUnit::from(&other).encode_to_bytes().unwrap()));
        let combined = [
            6, 0, 6, 0x93, 0xc6, 0x78, 0x23, 0x28, 0xc0, 1, 4, 0, 0x10, 0xa0, 0x40, 0x80,
        ];
        let tree = NalUnit::inspect_slice_with(&combined, &sets).tree;
        assert!(tree.diagnostics.is_empty(), "{tree}");
        assert_eq!(
            node(&tree, "message[1].payload.pic_struct").value,
            SyntaxValue::UInt(0)
        );
        for tree in [
            NalUnit::inspect_slice_with(TIMING, &sets).tree,
            NalUnit::inspect_slice(&combined).tree,
        ] {
            assert!(tree.diagnostics.is_empty(), "{tree}");
            assert!(tree.find_by_path("cpb_removal_delay").is_none());
            assert!(tree.find_by_path("payload_bytes").is_some());
        }
    }

    #[test]
    fn vcl_only_hrd_controls_timestamp_offset_width_including_zero() {
        let mut sps = sps();
        let vui = sps.vui_parameters.as_mut().unwrap();
        vui.vcl_hrd_parameters = vui.nal_hrd_parameters.take();
        for width in [0, 5] {
            let vui = sps.vui_parameters.as_mut().unwrap();
            vui.vcl_hrd_parameters.as_mut().unwrap().time_offset_length = width;
            let mut w = MsbBitWriter::new();
            w.write_bits(13, 31).unwrap();
            w.write_bits(7, 8).unwrap();
            w.write_bits(4, 0).unwrap();
            w.write_bit(true); // one timestamp
            w.write_bits(20, 0).unwrap(); // through seconds_flag
            if width != 0 {
                w.write_signed(width.into(), -6).unwrap();
            }
            let tree = inspect_payload(&sps, 1, w);
            assert_eq!(
                node(&tree, "cpb_removal_delay").value,
                SyntaxValue::UInt(31)
            );
            if width == 0 {
                assert!(tree.find_by_path("time_offset").is_none());
            } else {
                assert_eq!(node(&tree, "time_offset").value, SyntaxValue::Int(-6));
            }
        }
    }

    #[test]
    fn full_partial_and_absent_timestamps_without_hrd_use_signed_24_bit_offsets() {
        let mut sps = sps();
        let vui = sps.vui_parameters.as_mut().unwrap();
        vui.nal_hrd_parameters = None;
        vui.low_delay_hrd_flag = None;
        let mut w = MsbBitWriter::new();
        w.write_bits(4, 8).unwrap(); // frame tripling
        for full in [true, false] {
            w.write_bit(true);
            w.write_bits(8, 2).unwrap(); // ct_type, nuit_field_based_flag, counting_type
            w.write_bit(full);
            w.write_bits(10, 5).unwrap(); // discontinuity, cnt_dropped, n_frames
            if full {
                w.write_bits(6, 53).unwrap();
                w.write_bits(6, 29).unwrap();
                w.write_bits(5, 21).unwrap();
                w.write_signed(24, -23).unwrap();
                w.write_bit(false); // middle timestamp absent
            } else {
                w.write_bit(true);
                w.write_bits(6, 0).unwrap();
                w.write_bit(false); // no minutes or hours
                w.write_signed(24, 1).unwrap();
            }
        }
        let tree = inspect_payload(&sps, 1, w);
        assert_eq!(
            node(&tree, "pic_struct").value_info().unwrap().label,
            "Frame tripling"
        );
        assert_eq!(
            node(&tree, "clock_timestamp[0].ct_type")
                .value_info()
                .unwrap()
                .label,
            "Progressive"
        );
        assert_eq!(
            node(&tree, "clock_timestamp[0].counting_type")
                .value_info()
                .unwrap()
                .label,
            "DropZero"
        );
        assert_eq!(node(&tree, "hours_value").value, SyntaxValue::UInt(21));
        assert_eq!(
            node(&tree, "clock_timestamp[0].time_offset").value,
            SyntaxValue::Int(-23)
        );
        assert_eq!(
            node(&tree, "clock_timestamp[1].clock_timestamp_flag").value,
            SyntaxValue::Bool(false)
        );
        assert!(
            tree.find_by_path("clock_timestamp[2].minutes_value")
                .is_none()
        );
        let offset = node(&tree, "clock_timestamp[2].time_offset");
        assert_eq!(offset.value, SyntaxValue::Int(1));
        assert_eq!(offset.span.effective_bits, 24);
        assert!(!tree.ebsp_escapes.is_empty());
    }

    #[test]
    fn immediate_recovery_belongs_to_the_first_picture_and_needs_a_complete_sei() {
        use crate::nalu::{PictureAccess, is_random_access, picture_access};

        let nal = |bytes: &'static [u8]| NalUnit::decode_exact(bytes).unwrap();
        // x264 open-gop and intra-refresh respectively, 0 and 14 frames to recovery.
        let immediate = nal(&[6, 6, 1, 0xc4, 0x80]);
        let gradual = nal(&[6, 6, 2, 0x1f, 0x10, 0x80]);
        let non_idr = nal(&[0x41, 0x9a, 0x24, 0x6c]);
        let idr = nal(&[0x65, 0x88, 0x84, 0, 0x10]);
        // Equal declarations still have distinct physical origins. The
        // final matching recovery point is the one retained by the reader.
        let repeated = [&immediate, &immediate, &non_idr];
        assert_eq!(
            picture_access(
                repeated
                    .iter()
                    .enumerate()
                    .map(|(id, nal)| { (id, nal.header.nal_unit_type, nal.body.as_ref()) })
            ),
            Some(PictureAccess {
                first_vcl: 2,
                restart: Some(1)
            })
        );
        assert!(is_random_access(&[immediate.clone(), non_idr.clone()]));
        assert!(is_random_access(std::slice::from_ref(&idr)));
        assert!(!is_random_access(&[non_idr.clone(), idr]));
        assert!(!is_random_access(std::slice::from_ref(&immediate)));
        assert!(!is_random_access(&[non_idr.clone(), immediate.clone()]));
        assert!(!is_random_access(&[
            immediate,
            gradual.clone(),
            non_idr.clone()
        ]));
        for prefix in [
            gradual,
            nal(&[6, 6, 1, 0xcc, 0x80]),       // restricted slice group
            nal(&[6, 6, 1, 0xc4]),             // no RBSP trailing bits
            nal(&[6, 6, 1, 0xc4, 6, 2, 0x80]), // truncated second message
        ] {
            assert!(!is_random_access(&[prefix, non_idr.clone()]));
        }
    }

    #[test]
    fn damaged_payloads_stay_bounded_and_recovery_point_needs_no_sps() {
        let mut sets = AvcParameterSets::default();
        assert!(sets.observe_bytes(Bytes::from_static(SPS)));
        for (payload, bad) in [
            (&[6, 1, 0][..], "recovery_frame_cnt"),
            (&[0, 1, 0x80], "initial_cpb_removal_delay"),
            (&[1, 1, 0x80], "cpb_removal_delay"),
            (&[1, 4, 0, 0x10, 0xa9, 0x40], "pic_struct"),
        ] {
            let raw = [payload, &[6, 1, 0x75, 0x80]].concat();
            let report = inspect(&raw, Some(&sets));
            assert!(report.parsed.is_err());
            assert!(decode(&raw, Some(&sets)).is_err());
            let tree = report.tree;
            assert_ne!(node(&tree, bad).status, NodeStatus::Ok);
            assert_eq!(
                node(&tree, "message[0]").span.byte_range().end,
                payload.len()
            );
            assert_eq!(node(&tree, "message[1]").status, NodeStatus::Ok);
        }
        let tree = NalUnit::inspect_slice(&[6, 6, 1, 0x75, 0x80]).tree;
        assert!(tree.diagnostics.is_empty(), "{tree}");
        assert_eq!(
            node(&tree, "recovery_frame_cnt").value,
            SyntaxValue::UInt(2)
        );
        assert_eq!(
            node(&tree, "exact_match_flag").value,
            SyntaxValue::Bool(true)
        );
        assert_eq!(
            node(&tree, "broken_link_flag").value,
            SyntaxValue::Bool(false)
        );
        assert_eq!(
            node(&tree, "changing_slice_group_idc").value,
            SyntaxValue::UInt(2)
        );
        assert_eq!(
            node(&tree, "changing_slice_group_idc")
                .value_info()
                .unwrap()
                .label,
            "Slice group 1"
        );
    }
}
