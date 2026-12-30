//! H.274 §8.26. Remapping targets can differ from the decoded bit depth
//! and colour description. No display processing is implied by parsing.
use std::sync::Arc;
use wire_codec::{
    BitCursor, WireCodecError, WireCodecResult, WireSchema,
    cicp::{CicpColorPrimaries, CicpMatrixCoefficientsV4, CicpTransferCharacteristics},
};

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="colour_transform_info",spec=media_standards::H274_V4,syntax="8.26.1",semantics="8.26.2")]
#[wire_transient(
    colour_transform_cancel_flag,
    domain = Flag,
    doc = "Cancel earlier colour transform information for this layer."
)]
pub struct VvcColourTransformInfo {
    /// Application-selected purpose, including reserved values.
    #[wire(domain = Identifier)]
    pub colour_transform_id: u32,
    /// Absent for cancellation. Distinct IDs can coexist.
    #[wire(domain = Structure)]
    pub transform: Option<Arc<VvcColourTransform>>,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="colour_transform",spec=media_standards::H274_V4,syntax="8.26.1",semantics="8.26.2")]
#[wire_transient(
    colour_transform_video_signal_info_present_flag,
    domain = Flag,
    doc = "Colour description for the remapped output follows."
)]
#[wire_transient(
    colour_transform_cross_component_flag,
    domain = Flag,
    doc = "Signal the cross-component mode."
)]
#[wire_transient(
    colour_transform_lut2_present_flag,
    domain = Flag,
    doc = "An independent third-component table follows."
)]
#[wire_scope(lut, doc = "Coded colour component in syntax order.")]
#[wire_scope(point, doc = "Coded index in the component table.")]
pub struct VvcColourTransform {
    /// Continue in output order until replaced or the CLVS ends.
    #[wire(domain = Flag)]
    pub colour_transform_persistence_flag: bool,
    /// Absent fields inherit the VUI, subject to external signalling.
    #[wire(domain = Structure)]
    pub signal: Option<VvcColourTransformSignal>,
    /// Remapping bit depth minus eight. Codes 9–15 are reserved.
    #[wire(domain = Numeric)]
    pub colour_transform_bit_depth_minus8: u8,
    /// Base-two logarithm of the number of intervals, minus one.
    #[wire(domain = Numeric)]
    pub colour_transform_log2_number_of_points_per_lut_minus1: u8,
    /// None for independent components. Some(true) derives both
    /// chroma mappings from the first table and the chroma offset.
    #[wire(domain = Flag)]
    pub colour_transform_cross_comp_inferred_flag: Option<bool>,
    /// One, two or three coded tables. Each contains one more point
    /// than the signalled number of intervals.
    #[wire(domain = Numeric)]
    pub colour_transf_lut: Box<[Box<[u32]>]>,
    /// Present only in inferred cross-component mode.
    #[wire(domain = Numeric)]
    pub colour_transform_chroma_offset: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="colour_transform_signal",spec=media_standards::H274_V4,syntax="8.26.1",semantics="8.26.2")]
pub struct VvcColourTransformSignal {
    /// Coded range of the remapped picture.
    #[wire(domain = Flag)]
    pub colour_transform_full_range_flag: bool,
    /// Primaries of the remapped picture.
    #[wire(
        values = wire_codec::cicp::CicpColorPrimariesV4,
        reference(spec = media_standards::H273_V4, clause = "Table 2", role = value_table),
    )]
    pub colour_transform_primaries: CicpColorPrimaries,
    /// Transfer function of the remapped picture.
    #[wire(
        values = wire_codec::cicp::CicpTransferCharacteristicsV4,
        reference(spec = media_standards::H273_V4, clause = "Table 3", role = value_table),
    )]
    pub colour_transform_transfer_function: CicpTransferCharacteristics,
    /// Colour matrix of the remapped picture.
    #[wire(
        values = wire_codec::cicp::CicpMatrixCoefficientsV4,
        reference(spec = media_standards::H273_V4, clause = "Table 4", role = value_table),
    )]
    pub colour_transform_matrix_coefficients: CicpMatrixCoefficientsV4,
}

impl VvcColourTransformInfo {
    /// VVC prefix SEI payload type (H.266 D.2.1).
    pub const PAYLOAD_TYPE: u32 = 142;

    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let colour_transform_id = b.try_map_ue(f.colour_transform_id, |v| {
            (v < u64::from(u32::MAX))
                .then_some(v as u32)
                .ok_or(WireCodecError::InvalidData(
                    "colour transform ID exceeds 2^32 − 2",
                ))
        })?;
        let transform = if b.bit(f.colour_transform_cancel_flag)? {
            None
        } else {
            Some(Arc::new(b.scope(f.transform, VvcColourTransform::decode)?))
        };
        Ok(Self {
            colour_transform_id,
            transform,
        })
    }

    /// Syntax-only exclusions. A monochrome target also ignores CTI.
    pub fn ignored(&self) -> bool {
        matches!(self.colour_transform_id,256..=511|0x8000_0000..)
            || self
                .transform
                .as_ref()
                .is_some_and(|v| v.colour_transform_bit_depth_minus8 > 8)
    }
    pub(super) fn detail_bytes(&self) -> usize {
        self.transform.as_ref().map_or(0, |v| {
            2 * size_of::<usize>()
                + size_of_val(&**v)
                + size_of_val(&*v.colour_transf_lut)
                + v.colour_transf_lut
                    .iter()
                    .map(|row| size_of_val(&**row))
                    .sum::<usize>()
        })
    }
}

impl VvcColourTransform {
    /// Explicit or shared table for the indicated component. The
    /// inferred cross-component mode has no separate chroma tables.
    pub fn component_table(&self, component: usize) -> Option<&[u32]> {
        let index = if component == 2 && self.colour_transf_lut.len() == 2 {
            1
        } else {
            component
        };
        self.colour_transf_lut.get(index).map(AsRef::as_ref)
    }

    fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let colour_transform_persistence_flag = b.bit(f.colour_transform_persistence_flag)?;
        let signal = b
            .bit(f.colour_transform_video_signal_info_present_flag)?
            .then(|| b.scope(f.signal, VvcColourTransformSignal::decode))
            .transpose()?;
        let colour_transform_bit_depth_minus8 =
            b.u8_bits(f.colour_transform_bit_depth_minus8, 4)?;
        let colour_transform_log2_number_of_points_per_lut_minus1 =
            b.u8_bits(f.colour_transform_log2_number_of_points_per_lut_minus1, 3)?;
        let colour_transform_cross_comp_inferred_flag = b
            .bit(f.colour_transform_cross_component_flag)?
            .then(|| b.bit(f.colour_transform_cross_comp_inferred_flag))
            .transpose()?;
        // The three-bit exponent bounds each table to 3–257 entries.
        // The point width is 2–17 bits, or up to 24 for ignored depths.
        let log2 = u32::from(colour_transform_log2_number_of_points_per_lut_minus1) + 1;
        let width = 2 + 8 + u32::from(colour_transform_bit_depth_minus8) - log2;
        let points = (1u32 << log2) + 1;
        let table = |b: &mut _, component| read_lut(b, component, points, width);
        let first = table(b, 0)?;
        let (colour_transf_lut, colour_transform_chroma_offset) =
            if colour_transform_cross_comp_inferred_flag == Some(true) {
                (
                    vec![first],
                    Some(b.u32_bits(f.colour_transform_chroma_offset, width)?),
                )
            } else {
                let last = b.bit(f.colour_transform_lut2_present_flag)?;
                let second = table(b, 1)?;
                let tables = if last {
                    vec![first, second, table(b, 2)?]
                } else {
                    vec![first, second]
                };
                (tables, None)
            };
        Ok(Self {
            colour_transform_persistence_flag,
            signal,
            colour_transform_bit_depth_minus8,
            colour_transform_log2_number_of_points_per_lut_minus1,
            colour_transform_cross_comp_inferred_flag,
            colour_transf_lut: colour_transf_lut.into_boxed_slice(),
            colour_transform_chroma_offset,
        })
    }
}

fn read_lut(
    b: &mut impl BitCursor,
    component: u32,
    points: u32,
    width: u32,
) -> WireCodecResult<Box<[u32]>> {
    let f = VvcColourTransform::F;
    b.scope_indexed(f.lut, component, |b| {
        (0..points)
            .map(|i| b.scope_indexed(f.point, i, |b| b.u32_bits(f.colour_transf_lut, width)))
            .collect()
    })
}

impl VvcColourTransformSignal {
    fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            colour_transform_full_range_flag: b.bit(f.colour_transform_full_range_flag)?,
            colour_transform_primaries: b.try_map_bits(f.colour_transform_primaries, 8, |v| {
                CicpColorPrimaries::from_u8_opt(v as u8).ok_or(WireCodecError::InvalidData(
                    "forbidden colour transform primaries",
                ))
            })?,
            colour_transform_transfer_function: b.try_map_bits(
                f.colour_transform_transfer_function,
                8,
                |v| {
                    CicpTransferCharacteristics::from_u8_opt(v as u8).ok_or(
                        WireCodecError::InvalidData(
                            "forbidden colour transform transfer characteristics",
                        ),
                    )
                },
            )?,
            colour_transform_matrix_coefficients: b.try_map_bits(
                f.colour_transform_matrix_coefficients,
                8,
                |v| {
                    CicpMatrixCoefficientsV4::from_u8_opt(v as u8).ok_or(
                        WireCodecError::InvalidData(
                            "forbidden colour transform matrix coefficients",
                        ),
                    )
                },
            )?,
        })
    }
}
