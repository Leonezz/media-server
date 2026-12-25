//! AVC-specific supplemental enhancement information (H.264 Annex D).
//! Payload boundaries and emulation prevention are handled by codec-h26x.

use codec_h26x::{SeiReader, SeiRemainder};
use wire_codec::{BitCursor, FieldSpec, SyntaxTree, WireCodecError, WireCodecResult, WireSchema};

use crate::{slice::AvcParameterSets, sps::Sps, vui::hrd_parameters::HrdParameters};

#[derive(WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex D.1", semantics = "Annex D.2")]
#[wire_transient(
    seq_parameter_set_id,
    doc = "Identifies the sequence parameter set (0 to 31) supplying HRD parameters for this buffering period."
)]
#[wire_scope(
    nal_hrd,
    doc = "NAL HRD initial CPB removal delay entry, indexed by delivery schedule (SchedSelIdx)."
)]
#[wire_scope(
    vcl_hrd,
    doc = "VCL HRD initial CPB removal delay entry, indexed by delivery schedule (SchedSelIdx)."
)]
#[wire_transient(
    initial_cpb_removal_delay,
    doc = "Nonzero delay in 90 kHz ticks between initial CPB arrival and removal of the first access unit, with bit width from the active SPS HRD."
)]
#[wire_transient(
    initial_cpb_removal_delay_offset,
    doc = "Initial CPB delivery time offset in 90 kHz ticks paired with initial_cpb_removal_delay, using the same SPS HRD bit width."
)]
#[wire_transient(
    cpb_removal_delay,
    doc = "Clock ticks after the preceding buffering-period access unit before removing this access unit from the CPB, with width from the active SPS HRD."
)]
#[wire_transient(
    dpb_output_delay,
    doc = "Clock ticks between CPB removal and DPB output of the decoded picture, with width from the active SPS HRD."
)]
#[wire_transient(
    pic_struct,
    doc = "Display structure (frame, field, or frame doubling/tripling, 0 to 8) that also selects how many clock_timestamp slots follow (1 to 3)."
)]
#[wire_scope(
    clock_timestamp,
    doc = "Clock timestamp slot indexed by display output order within pic_struct, holding a presence flag and optional timestamp fields."
)]
#[wire_transient(
    clock_timestamp_flag,
    doc = "Indicates whether timestamp fields follow in this clock_timestamp slot."
)]
#[wire_transient(
    ct_type,
    doc = "Source picture scan type, with 0 for progressive, 1 for interlaced and 2 for unknown."
)]
#[wire_transient(
    nuit_field_based_flag,
    doc = "Selects field intervals (1) or frame intervals (0) for num_units_in_tick when computing the clock timestamp."
)]
#[wire_transient(
    counting_type,
    doc = "Method for counting and optionally dropping n_frames values (0 to 6)."
)]
#[wire_transient(
    full_timestamp_flag,
    doc = "When true, codes seconds, minutes, and hours unconditionally. When false, gates them with nested presence flags."
)]
#[wire_transient(
    discontinuity_flag,
    doc = "Indicates a discontinuity between the current and previous clock timestamps."
)]
#[wire_transient(
    cnt_dropped_flag,
    doc = "Indicates that one or more n_frames counts were skipped according to counting_type."
)]
#[wire_transient(
    n_frames,
    doc = "Eight-bit frame counter within the current second for the clock timestamp."
)]
#[wire_transient(
    seconds_flag,
    doc = "Signals a seconds value and the minutes presence flag in a partial timestamp."
)]
#[wire_transient(
    seconds_value,
    doc = "Seconds component of the clock timestamp (0 to 59)."
)]
#[wire_transient(
    minutes_flag,
    doc = "Signals a minutes value and the hours presence flag in a partial timestamp with seconds."
)]
#[wire_transient(
    minutes_value,
    doc = "Minutes component of the clock timestamp (0 to 59)."
)]
#[wire_transient(
    hours_flag,
    doc = "Signals an hours value in a partial timestamp that already includes minutes."
)]
#[wire_transient(hours_value, doc = "Hours component of the clock timestamp (0 to 23).")]
#[wire_transient(
    time_offset,
    doc = "Signed clock offset in units of 1/time_scale, coded in time_offset_length bits (24 bits when HRD is absent, omitted when length is zero)."
)]
#[wire_transient(
    recovery_frame_cnt,
    doc = "Number of frame_num increments in decoding order after this access unit before decoded output reaches the recovery point."
)]
#[wire_transient(
    exact_match_flag,
    doc = "Indicates whether pictures from the recovery point onward match decoding from the start of the sequence bit-for-bit."
)]
#[wire_transient(
    broken_link_flag,
    doc = "Indicates a broken link or splice at this access unit where pictures earlier in output order may be undecodable."
)]
#[wire_transient(
    changing_slice_group_idc,
    doc = "Indicates slice-group coverage during gradual decoding refresh (0 for full picture, 1 or 2 for restricted slice-group recovery)."
)]
struct Sei;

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

pub(crate) fn inspect(ebsp: &[u8], sets: Option<&AvcParameterSets>) -> SyntaxTree {
    // A buffering period narrows the context for subsequent messages within
    // this NAL. Never leak that choice into a different random-access lookup.
    let mut timing = sets.and_then(Timing::common);
    codec_h26x::inspect_sei_with(ebsp, &[], |b, message| {
        let kind = message.kind;
        match kind {
            0 => {
                timing = None;
                let id = b.try_map_ue(Sei::F.seq_parameter_set_id, |v| {
                    if v <= 31 {
                        Ok(v as u8)
                    } else {
                        Err(WireCodecError::InvalidData("AVC SEI SPS ID exceeds 31"))
                    }
                })?;
                let Some(sps) = sets
                    .and_then(|sets| sets.sequences().find(|sps| sps.seq_parameter_set_id == id))
                else {
                    return Ok(SeiRemainder::Opaque);
                };
                buffering_period(b, sps)?;
                timing = Timing::from_sps(sps);
            }
            1 => {
                let Some(layout) = timing else {
                    return Ok(SeiRemainder::Opaque);
                };
                pic_timing(b, layout)?;
            }
            6 => recovery_point(b)?,
            _ => return Ok(SeiRemainder::Opaque),
        }
        Ok(SeiRemainder::Extension)
    })
}

fn buffering_period(b: &mut SeiReader<'_>, sps: &Sps) -> WireCodecResult<()> {
    let Some(vui) = &sps.vui_parameters else {
        return Ok(());
    };
    let f = Sei::F;
    for (scope, parameters) in [
        (f.nal_hrd, &vui.nal_hrd_parameters),
        (f.vcl_hrd, &vui.vcl_hrd_parameters),
    ] {
        let Some(hrd) = parameters else { continue };
        let width = u32::from(hrd.initial_cpb_removal_delay_length_minus1) + 1;
        // Each HRD has its own count and width. The VUI reader bounds CPBs
        // to 32, but callers can also construct an avcC from public fields.
        if !(1..=32).contains(&hrd.sched_sels.len()) || width > 32 {
            return Err(WireCodecError::InvalidData("invalid AVC HRD schedule"));
        }
        for i in 0..hrd.sched_sels.len() as u32 {
            b.scope_indexed(scope, i, |b| {
                b.try_map_bits(f.initial_cpb_removal_delay, width, |v| {
                    if v == 0 {
                        Err(WireCodecError::InvalidData(
                            "zero initial CPB removal delay",
                        ))
                    } else {
                        Ok(v)
                    }
                })?;
                b.bits(f.initial_cpb_removal_delay_offset, width)
            })?;
        }
    }
    Ok(())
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

fn pic_timing(b: &mut SeiReader<'_>, timing: Timing) -> WireCodecResult<()> {
    let f = Sei::F;
    if timing.cpb_bits != 0 {
        b.bits(f.cpb_removal_delay, timing.cpb_bits)?;
        b.bits(f.dpb_output_delay, timing.dpb_bits)?;
    }
    if timing.pic_struct {
        // Table D-1. Frame doubling and tripling carry two and three slots.
        let pic_struct = bounded(b, f.pic_struct, 4, 8)?;
        let clocks = [1, 1, 1, 2, 2, 3, 3, 2, 3][pic_struct as usize];
        for i in 0..clocks {
            b.scope_indexed(f.clock_timestamp, i, |b| {
                if b.bit(f.clock_timestamp_flag)? {
                    clock_timestamp(b, timing.time_offset_bits)?;
                }
                Ok::<_, WireCodecError>(())
            })?;
        }
    }
    Ok(())
}

fn clock_timestamp(b: &mut SeiReader<'_>, offset_bits: u32) -> WireCodecResult<()> {
    let f = Sei::F;
    bounded(b, f.ct_type, 2, 2)?;
    b.bit(f.nuit_field_based_flag)?;
    bounded(b, f.counting_type, 5, 6)?;
    let full = b.bit(f.full_timestamp_flag)?;
    b.bit(f.discontinuity_flag)?;
    b.bit(f.cnt_dropped_flag)?;
    b.bits(f.n_frames, 8)?;
    if full || b.bit(f.seconds_flag)? {
        bounded(b, f.seconds_value, 6, 59)?;
        if full || b.bit(f.minutes_flag)? {
            bounded(b, f.minutes_value, 6, 59)?;
            if full || b.bit(f.hours_flag)? {
                bounded(b, f.hours_value, 5, 23)?;
            }
        }
    }
    if offset_bits > 0 {
        b.signed_bits(f.time_offset, offset_bits)?;
    }
    Ok(())
}

fn recovery_point(b: &mut SeiReader<'_>) -> WireCodecResult<()> {
    let f = Sei::F;
    b.try_map_ue(f.recovery_frame_cnt, |v| {
        u16::try_from(v)
            .map_err(|_| WireCodecError::InvalidData("AVC recovery_frame_cnt exceeds 65535"))
    })?;
    b.bit(f.exact_match_flag)?;
    b.bit(f.broken_link_flag)?;
    bounded(b, f.changing_slice_group_idc, 2, 2)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use tokio_util::bytes::Bytes;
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
        let tree = inspect(&rbsp_vec_to_ebsp_bytes(rbsp), Some(&sets));
        assert!(tree.diagnostics.is_empty(), "{tree}");
        tree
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
            let tree = inspect(&raw, Some(&sets));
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
    }
}
