//! HEVC §§7.3.2.2.3, 7.3.2.3.3. Resolve picture declarations against
//! the active SPS only when the PPS is used, since they may arrive out of order.

use wire_codec::{BitCursor, FieldSpec, WireCodecError::InvalidData, WireCodecResult, WireSchema};

use super::{se, ue};
use crate::params::{HevcChromaFormatIdc, HevcSps};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, wire_codec::InspectLabel)]
pub(crate) enum MotionResolution {
    #[default]
    Quarter = 0,
    Integer = 1,
    Slice = 2,
}

// The closed decoder enum contains only usable resolutions. The complete
// two-bit wire table also explains the rejected fourth code.
wire_codec::value_table! {
    MotionResolutionCode, "hevc.motion_vector_resolution_control_idc", media_standards::H265_V10, "7.4.3.2.3",
    [
        (Exact(MotionResolution::Quarter as u64), Assigned, "Quarter", "Use quarter-sample motion vectors for inter prediction."),
        (Exact(MotionResolution::Integer as u64), Assigned, "Integer", "Use integer-sample motion vectors for inter prediction."),
        (Exact(MotionResolution::Slice as u64), Assigned, "Slice", "The slice header selects the resolution with use_integer_mv_flag."),
        (Exact(3), Reserved, "Reserved", "Reserved for future motion vector resolution control."),
    ]
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Sequence {
    pub current: bool,
    pub palette: Option<Palette>,
    pub motion: MotionResolution,
    pub disable_boundary_filter: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Palette {
    pub max_size: u8,
    pub max_predictors: u8,
    pub initial: Vec<[u16; 3]>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Picture {
    pub current: bool,
    pub act: Option<ColourTransform>,
    pub predictors: Option<PicturePalette>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ColourTransform {
    pub slice_offsets: bool,
    pub offsets: [i8; 3],
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PicturePalette {
    pub entries: Vec<[u16; 3]>,
    depths: [u8; 3],
}

#[derive(WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "7.3.2.2.3", semantics = "7.4.3.2.3", syntax = "7.3.2.3.3", semantics = "7.4.3.3.3")]
#[wire_transient(
    sps_curr_pic_ref_enabled_flag,
    domain = Flag,
    syntax = "7.3.2.2.3",
    semantics = "7.4.3.2.3",
    doc = "Allows pictures in the sequence to use the current picture as a reference."
)]
#[wire_transient(
    palette_mode_enabled_flag,
    domain = Flag,
    syntax = "7.3.2.2.3",
    semantics = "7.4.3.2.3",
    doc = "Enables palette coding of blocks in the coded video sequence."
)]
#[wire_transient(
    palette_max_size,
    domain = Numeric,
    syntax = "7.3.2.2.3",
    semantics = "7.4.3.2.3",
    doc = "Maximum number of entries in a block palette."
)]
#[wire_transient(
    delta_palette_max_predictor_size,
    domain = Numeric,
    syntax = "7.3.2.2.3",
    semantics = "7.4.3.2.3",
    doc = "Difference between the maximum palette predictor size and the maximum palette size."
)]
#[wire_transient(
    sps_palette_predictor_initializers_present_flag,
    domain = Flag,
    syntax = "7.3.2.2.3",
    semantics = "7.4.3.2.3",
    doc = "Signals sequence-level initial entries for the palette predictor."
)]
#[wire_transient(
    sps_num_palette_predictor_initializers_minus1,
    domain = Numeric,
    syntax = "7.3.2.2.3",
    semantics = "7.4.3.2.3",
    doc = "Number of sequence-level palette predictor initializers minus one."
)]
#[wire_transient(
    sps_palette_predictor_initializer,
    domain = Numeric,
    syntax = "7.3.2.2.3",
    semantics = "7.4.3.2.3",
    doc = "Value of one component of a sequence-level palette predictor entry."
)]
#[wire_transient(
    motion_vector_resolution_control_idc,
    values = MotionResolutionCode,
    syntax = "7.3.2.2.3",
    semantics = "7.4.3.2.3",
    doc = "Selects quarter-sample, integer-sample or slice-controlled motion vector resolution."
)]
#[wire_transient(
    intra_boundary_filtering_disabled_flag,
    domain = Flag,
    syntax = "7.3.2.2.3",
    semantics = "7.4.3.2.3",
    doc = "Disables boundary filtering for applicable intra prediction modes."
)]
#[wire_transient(
    pps_curr_pic_ref_enabled_flag,
    domain = Flag,
    syntax = "7.3.2.3.3",
    semantics = "7.4.3.3.3",
    doc = "Enables use of the current picture as a reference for pictures using this PPS."
)]
#[wire_transient(
    residual_adaptive_colour_transform_enabled_flag,
    domain = Flag,
    syntax = "7.3.2.3.3",
    semantics = "7.4.3.3.3",
    doc = "Enables adaptive colour transformation of residual samples."
)]
#[wire_transient(
    pps_slice_act_qp_offsets_present_flag,
    domain = Flag,
    syntax = "7.3.2.3.3",
    semantics = "7.4.3.3.3",
    doc = "Signals that slices carry additional adaptive colour transform quantizer offsets."
)]
#[wire_transient(
    pps_act_y_qp_offset_plus5,
    domain = Numeric,
    syntax = "7.3.2.3.3",
    semantics = "7.4.3.3.3",
    doc = "Picture-level luma quantizer offset for adaptive colour transform plus five."
)]
#[wire_transient(
    pps_act_cb_qp_offset_plus5,
    domain = Numeric,
    syntax = "7.3.2.3.3",
    semantics = "7.4.3.3.3",
    doc = "Picture-level Cb quantizer offset for adaptive colour transform plus five."
)]
#[wire_transient(
    pps_act_cr_qp_offset_plus3,
    domain = Numeric,
    syntax = "7.3.2.3.3",
    semantics = "7.4.3.3.3",
    doc = "Picture-level Cr quantizer offset for adaptive colour transform plus three."
)]
#[wire_transient(
    pps_palette_predictor_initializers_present_flag,
    domain = Flag,
    syntax = "7.3.2.3.3",
    semantics = "7.4.3.3.3",
    doc = "Signals picture-level palette predictor initialization information."
)]
#[wire_transient(
    pps_num_palette_predictor_initializers,
    domain = Numeric,
    syntax = "7.3.2.3.3",
    semantics = "7.4.3.3.3",
    doc = "Number of picture-level initial entries for the palette predictor."
)]
#[wire_transient(
    monochrome_palette_flag,
    domain = Flag,
    syntax = "7.3.2.3.3",
    semantics = "7.4.3.3.3",
    doc = "Specifies that each palette initializer has only a luma component."
)]
#[wire_transient(
    luma_bit_depth_entry_minus8,
    domain = Numeric,
    syntax = "7.3.2.3.3",
    semantics = "7.4.3.3.3",
    doc = "Number of bits per luma initializer value minus eight."
)]
#[wire_transient(
    chroma_bit_depth_entry_minus8,
    domain = Numeric,
    syntax = "7.3.2.3.3",
    semantics = "7.4.3.3.3",
    doc = "Number of bits per chroma initializer value minus eight."
)]
#[wire_transient(
    pps_palette_predictor_initializer,
    domain = Numeric,
    syntax = "7.3.2.3.3",
    semantics = "7.4.3.3.3",
    doc = "Value of one component of a picture-level palette predictor entry."
)]
#[wire_scope(
    component,
    doc = "Initializer values for one component in palette order."
)]
#[wire_scope(entry, doc = "One indexed initializer within the current component.")]
struct Fields;

fn component_depths(sps: &HevcSps) -> [u8; 3] {
    let chroma = if sps.chroma_format_idc == HevcChromaFormatIdc::Monochrome {
        0
    } else {
        sps.bit_depth_chroma.get()
    };
    [sps.bit_depth_luma.get(), chroma, chroma]
}

// Both parameter sets signal entries in component-major order. Annex A
// bounds the predictor to 128 entries and each component to 16 bits.
fn entries(
    b: &mut impl BitCursor,
    field: FieldSpec,
    count: usize,
    depths: [u8; 3],
) -> WireCodecResult<Vec<[u16; 3]>> {
    let f = Fields::F;
    let mut values = vec![[0; 3]; count];
    for (component, depth) in depths
        .into_iter()
        .enumerate()
        .take_while(|&(_, bits)| bits != 0)
    {
        b.scope_indexed(f.component, component as u32, |b| -> WireCodecResult<()> {
            for (i, row) in values.iter_mut().enumerate() {
                row[component] =
                    b.scope_indexed(f.entry, i as u32, |b| b.u16_bits(field, u32::from(depth)))?;
            }
            Ok(())
        })?;
    }
    Ok(values)
}

impl Sequence {
    pub(super) fn read(b: &mut impl BitCursor, sps: &HevcSps) -> WireCodecResult<Self> {
        let f = Fields::F;
        let current = b.bit(f.sps_curr_pic_ref_enabled_flag)?;
        let palette = if b.bit(f.palette_mode_enabled_flag)? {
            let max_size = ue(b, f.palette_max_size, 64)?;
            let delta = ue(
                b,
                f.delta_palette_max_predictor_size,
                if max_size == 0 { 0 } else { 128 - max_size },
            )?;
            let max_predictors = max_size + delta;
            let present =
                b.try_map_bit(f.sps_palette_predictor_initializers_present_flag, |v| {
                    if v && max_size == 0 {
                        Err(InvalidData("palette initializer for empty HEVC palette"))
                    } else {
                        Ok(v)
                    }
                })?;
            let initial = if present {
                let count = ue(
                    b,
                    f.sps_num_palette_predictor_initializers_minus1,
                    max_predictors - 1,
                )? + 1;
                entries(
                    b,
                    f.sps_palette_predictor_initializer,
                    count as usize,
                    component_depths(sps),
                )?
            } else {
                Vec::new()
            };
            Some(Palette {
                max_size: max_size as u8,
                max_predictors: max_predictors as u8,
                initial,
            })
        } else {
            None
        };
        let motion =
            b.try_map_bits(f.motion_vector_resolution_control_idc, 2, |idc| match idc {
                0 => Ok(MotionResolution::Quarter),
                1 => Ok(MotionResolution::Integer),
                2 => Ok(MotionResolution::Slice),
                _ => Err(InvalidData("reserved HEVC motion vector resolution")),
            })?;
        let disable_boundary_filter = b.bit(f.intra_boundary_filtering_disabled_flag)?;
        Ok(Self {
            current,
            palette,
            motion,
            disable_boundary_filter,
        })
    }
}

impl Picture {
    pub(super) fn read(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Fields::F;
        let current = b.bit(f.pps_curr_pic_ref_enabled_flag)?;
        let act = if b.bit(f.residual_adaptive_colour_transform_enabled_flag)? {
            Some(ColourTransform {
                slice_offsets: b.bit(f.pps_slice_act_qp_offsets_present_flag)?,
                offsets: [
                    se(b, f.pps_act_y_qp_offset_plus5, -7, 17)? as i8 - 5,
                    se(b, f.pps_act_cb_qp_offset_plus5, -7, 17)? as i8 - 5,
                    se(b, f.pps_act_cr_qp_offset_plus3, -9, 15)? as i8 - 3,
                ],
            })
        } else {
            None
        };
        let predictors = if b.bit(f.pps_palette_predictor_initializers_present_flag)? {
            let count = ue(b, f.pps_num_palette_predictor_initializers, 128)? as usize;
            // Present with zero entries overrides the SPS predictor with an
            // empty one. No component descriptors follow in this case.
            if count == 0 {
                Some(PicturePalette::default())
            } else {
                let mono = b.bit(f.monochrome_palette_flag)?;
                let luma = 8 + ue(b, f.luma_bit_depth_entry_minus8, 8)? as u8;
                let chroma = if mono {
                    0
                } else {
                    8 + ue(b, f.chroma_bit_depth_entry_minus8, 8)? as u8
                };
                let depths = [luma, chroma, chroma];
                Some(PicturePalette {
                    entries: entries(b, f.pps_palette_predictor_initializer, count, depths)?,
                    depths,
                })
            }
        } else {
            None
        };
        Ok(Self {
            current,
            act,
            predictors,
        })
    }

    pub(super) fn check(&self, sps: &HevcSps, sequence: &Sequence) -> WireCodecResult<()> {
        if self.current && !sequence.current {
            return Err(InvalidData(
                "HEVC current picture reference not enabled by SPS",
            ));
        }
        if self.act.is_some()
            && (sps.chroma_format_idc != HevcChromaFormatIdc::Chroma444
                || sps.separate_colour_plane_flag)
        {
            return Err(InvalidData(
                "HEVC adaptive colour transform requires a common 4:4:4 plane set",
            ));
        }
        if let Some(init) = &self.predictors {
            let Some(palette) = &sequence.palette else {
                return Err(InvalidData("HEVC picture palette without sequence palette"));
            };
            if palette.max_size == 0
                || init.entries.len() > usize::from(palette.max_predictors)
                || (!init.entries.is_empty() && init.depths != component_depths(sps))
            {
                return Err(InvalidData("HEVC picture palette contradicts active SPS"));
            }
        }
        Ok(())
    }
}

// HM 16.21 + SCM 8.8. The same five 4:4:4 entries are transmitted
// first in an SPS and then as a PPS override. Offsets are physical EBSP bits.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        params::HevcPps,
        slice::{SlicePps, SliceSps},
    };
    use wire_codec::{
        BitHit, BitPos, NodeStatus, RbspBitReader, SyntaxTree, SyntaxValue, inspect_rbsp,
    };

    const SPS: &[u8] = &[
        0x01, 0x09, 0x00, 0x40, 0x00, 0x00, 0x0e, 0x0c, 0x00, 0x00, 0x03, 0x00, 0x00, 0x7b, 0x90,
        0x08, 0x41, 0x0f, 0xf2, 0xfc, 0x92, 0x36, 0xcf, 0x6d, 0x90, 0xf3, 0x20, 0x40, 0x02, 0x14,
        0xab, 0x50, 0x26, 0x75, 0x01, 0x8d, 0xd2, 0xa8, 0xf7, 0x84, 0x10, 0x55, 0x2b, 0x7a, 0x06,
        0x86,
    ];
    const PPS: &[u8] = &[
        0xc1, 0x90, 0x95, 0x81, 0x16, 0x43, 0x64, 0xcd, 0x6a, 0x04, 0xce, 0xa0, 0x31, 0xba, 0x55,
        0x1e, 0xf0, 0x82, 0x0a, 0xa5, 0x6f, 0x40, 0xd2,
    ];
    const INTRA: &[u8] = &[
        0x01, 0x09, 0x00, 0x40, 0x00, 0x00, 0x0e, 0x0c, 0x00, 0x00, 0x03, 0x00, 0x00, 0x7b, 0x90,
        0x08, 0x41, 0x0f, 0xf2, 0xfc, 0x92, 0x36, 0xcf, 0x6d, 0x90, 0xf3, 0x06,
    ];

    fn check_entries(tree: &SyntaxTree, prefix: &str, start: u64) {
        let values = [
            [90, 110, 130],
            [129, 149, 169],
            [51, 71, 91],
            [168, 188, 208],
            [12, 32, 52],
        ];
        assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
        for (i, row) in values.into_iter().enumerate() {
            for (c, value) in row.into_iter().enumerate() {
                let path = format!(
                    "{prefix}_scc_extension.component[{c}].entry[{i}].{prefix}_palette_predictor_initializer"
                );
                let entry = tree.find_by_path(&path).unwrap();
                let bit = start + 8 * (c * 5 + i) as u64;
                assert_eq!(entry.value, SyntaxValue::UInt(value));
                assert_eq!(
                    entry.span.start.to_wire_bits()..entry.span.end.to_wire_bits(),
                    bit..bit + 8
                );
                assert_eq!(tree.node_at_bit(entry.span.start), BitHit::Node(entry.id));
            }
        }
        let stop = tree
            .find_by_path("rbsp_trailing_bits.rbsp_stop_one_bit")
            .unwrap();
        assert_eq!(stop.value, SyntaxValue::Bool(true));
        assert_eq!(stop.span.effective_bits, 1);
    }

    #[test]
    fn palette_initializers_keep_every_component_and_active_depth() {
        let parse = |b: &[u8]| SliceSps::decode_rbsp(&mut RbspBitReader::new(b));
        let sps = parse(SPS).unwrap();
        let report = inspect_rbsp(HevcSps::F.sps_rbsp, SPS, |b| SliceSps::decode_rbsp(b));
        assert_eq!(report.parsed.unwrap(), sps);
        check_entries(&report.tree, "sps", 243);
        assert_eq!(report.tree.ebsp_escapes.len(), 1);
        let palette = sps.screen.palette.as_ref().unwrap();
        assert_eq!((palette.max_size, palette.max_predictors), (63, 128));
        assert_eq!(palette.initial[4], [12, 32, 52]);
        let pps = SlicePps::decode_rbsp(&mut RbspBitReader::new(PPS)).unwrap();
        let report = inspect_rbsp(HevcPps::F.pps_rbsp, PPS, |b| SlicePps::decode_rbsp(b));
        assert_eq!(report.parsed.unwrap(), pps);
        check_entries(&report.tree, "pps", 62);
        assert_eq!(
            pps.screen.predictors.as_ref().unwrap().entries,
            palette.initial
        );
        pps.screen.check(&sps.sps, &sps.screen).unwrap();
        let other = parse(INTRA).unwrap();
        assert!(pps.screen.check(&other.sps, &other.screen).is_err());
        let mut incompatible = sps.sps;
        incompatible.bit_depth_chroma = crate::params::HevcBitDepth::BIT10;
        assert!(pps.screen.check(&incompatible, &sps.screen).is_err());
    }

    #[test]
    fn picture_tools_are_checked_against_the_active_sequence() {
        let sps = SliceSps::decode_rbsp(&mut RbspBitReader::new(SPS)).unwrap();
        // No current reference or ACT. An explicit empty list supersedes
        // the five predictors in the SPS, unlike the absent flag.
        let empty = Picture::read(&mut RbspBitReader::new(&[0b0011_0000])).unwrap();
        assert!(empty.predictors.as_ref().unwrap().entries.is_empty());
        empty.check(&sps.sps, &sps.screen).unwrap();
        let none = Picture::read(&mut RbspBitReader::new(&[0])).unwrap();
        assert!(none.predictors.is_none());
        let current = Picture::read(&mut RbspBitReader::new(&[0x80])).unwrap();
        assert!(current.check(&sps.sps, &Sequence::default()).is_err());
        let act = Picture::read(&mut RbspBitReader::new(&[0b0101_1100])).unwrap();
        assert_eq!(act.act.as_ref().unwrap().offsets, [-5, -5, -3]);
        act.check(&sps.sps, &sps.screen).unwrap();
        let mut other = sps.sps;
        other.chroma_format_idc = HevcChromaFormatIdc::Chroma420;
        assert!(act.check(&other, &sps.screen).is_err());
    }

    #[test]
    fn truncated_entries_and_reserved_motion_resolution_keep_the_bad_field() {
        for end in 31..SPS.len() {
            let raw = &SPS[..end];
            let report = inspect_rbsp(HevcSps::F.sps_rbsp, raw, |b| SliceSps::decode_rbsp(b));
            assert!(
                report.parsed.is_err() && !report.tree.diagnostics.is_empty(),
                "{end}"
            );
            assert!(SliceSps::decode_rbsp(&mut RbspBitReader::new(raw)).is_err());
        }
        for end in 8..PPS.len() {
            let raw = &PPS[..end];
            let report = inspect_rbsp(HevcPps::F.pps_rbsp, raw, |b| SlicePps::decode_rbsp(b));
            assert!(report.parsed.is_err() && !report.tree.diagnostics.is_empty());
            assert!(SlicePps::decode_rbsp(&mut RbspBitReader::new(raw)).is_err());
        }
        let mut bad = SPS.to_vec();
        // The last byte holds motion_vector_resolution_control_idc at bits 3..5.
        *bad.last_mut().unwrap() |= 0x18;
        let report = inspect_rbsp(HevcSps::F.sps_rbsp, &bad, |b| SliceSps::decode_rbsp(b));
        assert!(report.parsed.is_err());
        let n = report
            .tree
            .find_by_path("sps_scc_extension.motion_vector_resolution_control_idc")
            .unwrap();
        assert_eq!(n.status, NodeStatus::Invalid);
        assert_eq!(n.span.start, BitPos::new(45, 3));
        assert_eq!(
            n.value_info().unwrap().status,
            wire_codec::ValueStatus::Reserved
        );
        let codes = n.semantics().field.semantics.values.unwrap();
        for (raw, label) in [(0, "Quarter"), (1, "Integer"), (2, "Slice")] {
            assert_eq!(codes.lookup(raw).unwrap().label, label);
        }
        assert!(codes.lookup(4).is_none());
        assert_eq!(report.tree.diagnostics[0].node_id, n.id);
        for raw in [[INTRA, &[0]].concat(), {
            let mut d = INTRA.to_vec();
            *d.last_mut().unwrap() |= 1;
            d
        }] {
            assert!(SliceSps::decode_rbsp(&mut RbspBitReader::new(&raw)).is_err());
        }
    }
}
