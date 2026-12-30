//! AV2 v1.0.0 §§5.15 and 6.14. Content interpretation describes the
//! presentation of a decoded picture, independently of pixel reconstruction.

mod write;

use std::{borrow::Cow, num::NonZeroU32};

use wire_codec::{
    BitCursor, FieldSpec, InspectLabel, InspectValues, RefRole, SyntaxValue, ValueInfo, ValueKey,
    ValueStatus, ValueTable, WireCodecError, WireSchema,
    cicp::{
        CicpColorPrimaries, CicpMatrixCoefficientsV4, CicpTransferCharacteristics,
        CicpTransferCharacteristicsV4,
    },
};

use crate::{
    codes::byte_codes,
    errors::{Av2CodecError, Av2CodecResult},
    seq::bounded_uvlc,
};

byte_codes! {
    Av2ScanType, "ci_scan_type_idc", "av2.ci_scan_type", "6.14", {
        0 => Unspecified, "Unspecified";
        1 => Progressive, "Progressive frame";
        2 => InterlacedField, "Interlaced field";
        3 => ComplementaryFields, "Interlaced complementary field pair";
    }
}

byte_codes! {
    Av2ColorDescriptionIdc, "ci_color_description_idc", "av2.color_description_idc", "Table 6.13", {
        0 => Explicit, "Explicit CICP";
        1 => Bt709Sdr, "BT.709 SDR";
        2 => Bt2100Pq, "BT.2100 PQ";
        3 => Bt2100Hlg, "BT.2100 HLG";
        4 => Srgb, "sRGB";
        5 => Sycc, "sYCC";
    }
    reserved ReservedColorDescription, 6..=127;
}

byte_codes! {
    Av2ChromaPosition, "ci_chroma_sample_position", "av2.chroma_position", "6.14", {
        0 => Left, "CSP_LEFT";
        1 => Center, "CSP_CENTER";
        2 => TopLeft, "CSP_TOPLEFT";
        3 => Top, "CSP_TOP";
        4 => BottomLeft, "CSP_BOTTOMLEFT";
        5 => Bottom, "CSP_BOTTOM";
        6 => Unspecified, "CSP_UNSPECIFIED";
    }
}

byte_codes! {
    Av2AspectRatioIdc, "ci_aspect_ratio_idc", "av2.ci_aspect_ratio_idc", "5.15", {
        0 => Unspecified, "Unspecified";
        1 => Square, "1:1";
        2 => Ratio12_11, "12:11";
        3 => Ratio10_11, "10:11";
        4 => Ratio16_11, "16:11";
        5 => Ratio40_33, "40:33";
        6 => Ratio24_11, "24:11";
        7 => Ratio20_11, "20:11";
        8 => Ratio32_11, "32:11";
        9 => Ratio80_33, "80:33";
        10 => Ratio18_11, "18:11";
        11 => Ratio15_11, "15:11";
        12 => Ratio64_33, "64:33";
        13 => Ratio160_99, "160:99";
        14 => Ratio4_3, "4:3";
        15 => Ratio3_2, "3:2";
        16 => Ratio2_1, "2:1";
        255 => Extended, "Explicit sample aspect ratio";
    }
}

/// §6.10.6 reserves three transfer codes, including H.273's BT.2020 12-bit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Av2TransferCharacteristics {
    Cicp(CicpTransferCharacteristics),
    Reserved0,
    Reserved3,
    Reserved15,
}

impl TryFrom<u8> for Av2TransferCharacteristics {
    type Error = WireCodecError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Ok(match value {
            0 => Self::Reserved0,
            3 => Self::Reserved3,
            15 => Self::Reserved15,
            _ => Self::Cicp(value.try_into()?),
        })
    }
}

impl Av2TransferCharacteristics {
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Cicp(v) => v.as_u8(),
            Self::Reserved0 => 0,
            Self::Reserved3 => 3,
            Self::Reserved15 => 15,
        }
    }
}

impl From<Av2TransferCharacteristics> for u8 {
    fn from(value: Av2TransferCharacteristics) -> Self {
        value.as_u8()
    }
}

// §6.10.6 follows H.273 except that code 15 is reserved in AV2.
// Project that one row. All other assignments come from the shared edition.
impl InspectValues for Av2TransferCharacteristics {
    const TABLE: &'static ValueTable = {
        const BASE: &[ValueInfo] = CicpTransferCharacteristicsV4::TABLE.entries();
        const ROWS: [ValueInfo; BASE.len()] = {
            let mut rows = [BASE[0]; BASE.len()];
            let mut i = 0;
            while i < BASE.len() {
                let row = BASE[i];
                rows[i] = match row.key {
                    ValueKey::Exact(code)
                        if code == Av2TransferCharacteristics::Reserved15.as_u8() as u64 =>
                    {
                        ValueInfo {
                            label: "Reserved by AOMedia",
                            summary: Some("Reserved for AOMedia use in AV2."),
                            status: ValueStatus::Reserved,
                            ..row
                        }
                    }
                    _ => row,
                };
                i += 1;
            }
            rows
        };
        static TABLE: ValueTable = ValueTable::new(
            "av2.transfer_characteristics",
            &[
                media_standards::AV2.reference(RefRole::ValueTable, Some("6.10.6")),
                wire_codec::cicp::H273_V4.reference(RefRole::ValueTable, Some("8.2")),
            ],
            &ROWS,
        );
        &TABLE
    };
}

impl InspectLabel for Av2TransferCharacteristics {
    fn value_info(&self) -> Option<&'static ValueInfo> {
        Self::TABLE.lookup(u64::from(self.as_u8()))
    }

    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        match self {
            Self::Cicp(v) => v.inspect_label(),
            _ => Some(Cow::Borrowed("Reserved by AOMedia")),
        }
    }
}

/// Table 6.15 follows H.273 v4, retaining code 3 as an AV2 reservation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Av2MatrixCoefficients {
    Cicp(CicpMatrixCoefficientsV4),
    Reserved3,
}

impl TryFrom<u8> for Av2MatrixCoefficients {
    type Error = WireCodecError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Ok(match value {
            3 => Self::Reserved3,
            _ => Self::Cicp(value.try_into()?),
        })
    }
}

impl Av2MatrixCoefficients {
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Cicp(v) => v.as_u8(),
            Self::Reserved3 => 3,
        }
    }
}

impl From<Av2MatrixCoefficients> for u8 {
    fn from(value: Av2MatrixCoefficients) -> Self {
        value.as_u8()
    }
}

impl InspectLabel for Av2MatrixCoefficients {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        match self {
            Self::Cicp(v) => v.inspect_label(),
            Self::Reserved3 => Some(Cow::Borrowed("Reserved by AOMedia")),
        }
    }
}

/// Resolved Table 6.13 values, including the independently signalled range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av2Color {
    pub primaries: CicpColorPrimaries,
    pub transfer: Av2TransferCharacteristics,
    pub matrix: Av2MatrixCoefficients,
    pub full_range: bool,
}

impl Av2Color {
    /// Combine two descriptions of the same layer. Only a CICP
    /// `Unspecified` component can be supplied by the other description.
    /// The independently signalled range must agree (§6.10.6).
    pub fn merge(self, other: Self) -> Option<Self> {
        fn component<T: Eq>(a: T, b: T, unspecified: T) -> Option<T> {
            if a == b || b == unspecified {
                Some(a)
            } else {
                (a == unspecified).then_some(b)
            }
        }

        if self.full_range != other.full_range {
            return None;
        }
        Some(Self {
            primaries: component(
                self.primaries,
                other.primaries,
                CicpColorPrimaries::Unspecified,
            )?,
            transfer: component(
                self.transfer,
                other.transfer,
                Av2TransferCharacteristics::Cicp(CicpTransferCharacteristics::Unspecified),
            )?,
            matrix: component(
                self.matrix,
                other.matrix,
                Av2MatrixCoefficients::Cicp(CicpMatrixCoefficientsV4::Unspecified),
            )?,
            full_range: self.full_range,
        })
    }

    /// §6.17.2 compares the assigned colour space of the two reconstructions.
    /// Studio/full swing is a separate sample representation (§6.10.6).
    /// Reserved or unspecified components cannot prove a mismatch.
    pub(crate) fn conflicts_with(self, other: Self) -> bool {
        use CicpColorPrimaries as P;
        use CicpMatrixCoefficientsV4 as M;
        use CicpTransferCharacteristics as T;

        let primaries = |p| !matches!(p, P::Unspecified | P::FutureReserved(_));
        let transfer = |t| {
            matches!(t, Av2TransferCharacteristics::Cicp(v)
                if !matches!(v, T::Unspecified | T::FutureReserved(_)))
        };
        let matrix = |m| {
            !matches!(
                m,
                Av2MatrixCoefficients::Reserved3
                    | Av2MatrixCoefficients::Cicp(M::Unspecified | M::FutureReserved(_))
            )
        };
        (self.primaries != other.primaries
            && primaries(self.primaries)
            && primaries(other.primaries))
            || (self.transfer != other.transfer
                && transfer(self.transfer)
                && transfer(other.transfer))
            || (self.matrix != other.matrix && matrix(self.matrix) && matrix(other.matrix))
    }

    /// Project external CICP properties into AV2 without narrowing a 16-bit
    /// code or reinterpreting an AV2 reservation as an assigned H.273 value.
    pub fn try_new(
        primaries: u16,
        transfer: u16,
        matrix: u16,
        full_range: bool,
    ) -> Av2CodecResult<Self> {
        let code =
            |field, value| u8::try_from(value).map_err(|_| Av2CodecError::invalid(field, value));
        let primaries = CicpColorPrimaries::try_from(code("ci_color_primaries", primaries)?)?;
        let transfer =
            Av2TransferCharacteristics::try_from(code("ci_transfer_characteristics", transfer)?)?;
        if !matches!(transfer, Av2TransferCharacteristics::Cicp(_)) {
            return Err(Av2CodecError::invalid(
                "external ci_transfer_characteristics",
                transfer.as_u8(),
            ));
        }
        let matrix = Av2MatrixCoefficients::try_from(code("ci_matrix_coefficients", matrix)?)?;
        if matrix == Av2MatrixCoefficients::Reserved3 {
            return Err(Av2CodecError::invalid(
                "external ci_matrix_coefficients",
                matrix.as_u8(),
            ));
        }
        Ok(Self {
            primaries,
            transfer,
            matrix,
            full_range,
        })
    }
}

/// Only the explicit form of the description carries these three bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_ci_explicit_color", spec = media_standards::AV2, syntax = "5.15", semantics = "6.10.6")]
pub struct Av2ExplicitColor {
    /// Colour primaries in Table 6.14.
    #[wire(values = wire_codec::cicp::CicpColorPrimariesV4)]
    pub ci_color_primaries: CicpColorPrimaries,
    /// Transfer characteristics including AV2 reservations.
    #[wire(values = Av2TransferCharacteristics)]
    pub ci_transfer_characteristics: Av2TransferCharacteristics,
    /// Matrix transform in Table 6.15.
    #[wire(values = wire_codec::cicp::CicpMatrixCoefficientsV4)]
    pub ci_matrix_coefficients: Av2MatrixCoefficients,
}

impl Av2ExplicitColor {
    fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            ci_color_primaries: b.try_map_bits(f.ci_color_primaries, 8, |v| {
                CicpColorPrimaries::try_from(v as u8)
            })?,
            ci_transfer_characteristics: b.try_map_bits(f.ci_transfer_characteristics, 8, |v| {
                Av2TransferCharacteristics::try_from(v as u8)
            })?,
            ci_matrix_coefficients: b.try_map_bits(f.ci_matrix_coefficients, 8, |v| {
                Av2MatrixCoefficients::try_from(v as u8)
            })?,
        })
    }
}

/// The coded selector distinguishes a preset from the same explicit triplet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_ci_color_description", spec = media_standards::AV2, syntax = "5.15", semantics = "6.14")]
#[wire_scope(
    prefix,
    syntax = "4.11.10",
    doc = "One unary Rice-Golomb prefix decision."
)]
#[wire_transient(
    rg_bit,
    domain = Flag,
    syntax = "4.11.10",
    doc = "One for another quotient unit, zero to terminate."
)]
#[wire_transient(
    remainder,
    domain = Numeric,
    syntax = "4.11.10",
    doc = "Two low bits of the colour description index."
)]
#[wire_computed(value, values = Av2ColorDescriptionIdc, doc = "Colour description index decoded from rg(2).")]
pub struct Av2ColorDescription {
    /// Rice-Golomb coded combination of primaries, transfer and matrix.
    #[wire(values = Av2ColorDescriptionIdc)]
    pub ci_color_description_idc: Av2ColorDescriptionIdc,
    /// Explicit colour codes when the index is zero.
    #[wire(domain = Structure)]
    pub explicit: Option<Av2ExplicitColor>,
    /// True for full swing, false for studio swing.
    #[wire(domain = Flag)]
    pub ci_full_range_flag: bool,
}

impl Av2ColorDescription {
    const REMAINDER_BITS: u32 = 2;

    fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        let ci_color_description_idc = b.scope(f.ci_color_description_idc, Self::read_idc)?;
        let explicit = (ci_color_description_idc == Av2ColorDescriptionIdc::Explicit)
            .then(|| Av2ExplicitColor::parse(b))
            .transpose()?;
        Ok(Self {
            ci_color_description_idc,
            explicit,
            ci_full_range_flag: b.bit(f.ci_full_range_flag)?,
        })
    }

    pub(crate) fn read_idc<B: BitCursor>(b: &mut B) -> Av2CodecResult<Av2ColorDescriptionIdc> {
        let f = Self::F;
        let value = crate::codes::rice_golomb::<{ Self::REMAINDER_BITS }>(
            b,
            f.prefix,
            f.rg_bit,
            f.remainder,
        )?;
        let idc = Av2ColorDescriptionIdc::try_from(value as u8)?;
        b.computed(f.value, || {
            (SyntaxValue::UInt(value.into()), idc.inspect_label())
        });
        Ok(idc)
    }

    /// Reserved selectors have no assigned triplet. Preserve their syntax
    /// and range flag without treating them as explicit colour bytes.
    pub fn color(&self) -> Option<Av2Color> {
        use Av2ColorDescriptionIdc as Id;
        use CicpColorPrimaries as P;
        use CicpMatrixCoefficientsV4 as M;
        use CicpTransferCharacteristics as T;
        let (primaries, transfer, matrix) = match self.ci_color_description_idc {
            Id::Explicit => {
                let value = self.explicit?;
                return Some(Av2Color {
                    primaries: value.ci_color_primaries,
                    transfer: value.ci_transfer_characteristics,
                    matrix: value.ci_matrix_coefficients,
                    full_range: self.ci_full_range_flag,
                });
            }
            Id::Bt709Sdr => (P::Bt709, T::Bt709, M::Bt709),
            Id::Bt2100Pq => (P::Bt2020, T::Pq, M::Bt2020Ncl),
            Id::Bt2100Hlg => (P::Bt2020, T::Hlg, M::Bt2020Ncl),
            Id::Srgb => (P::Bt709, T::Srgb, M::Identity),
            Id::Sycc => (P::Bt709, T::Srgb, M::Bt470Bg),
            Id::Reserved(_) => return None,
        };
        Some(Av2Color {
            primaries,
            transfer: Av2TransferCharacteristics::Cicp(transfer),
            matrix: Av2MatrixCoefficients::Cicp(matrix),
            full_range: self.ci_full_range_flag,
        })
    }
}

/// Sampling grid for both fields. Progressive pictures code only the top position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_ci_chroma_positions", spec = media_standards::AV2, syntax = "5.15", semantics = "6.14")]
pub struct Av2ChromaPositions {
    /// Top field or progressive frame grid.
    #[wire(values = Av2ChromaPosition)]
    pub ci_chroma_sample_position_top: Av2ChromaPosition,
    /// Bottom field grid, inferred equal to the top for progressive frames.
    #[wire(values = Av2ChromaPosition)]
    pub ci_chroma_sample_position_bottom: Av2ChromaPosition,
}

impl Av2ChromaPositions {
    fn parse<B: BitCursor>(b: &mut B, scan: Av2ScanType) -> Av2CodecResult<Self> {
        let f = Self::F;
        let mut position = |field: FieldSpec| {
            // CSP_UNSPECIFIED is a default and cannot occur on the wire.
            let max = Av2ChromaPosition::Bottom.as_u8();
            let v = bounded_uvlc(b, field, field.descriptor().name, max.into())?;
            Av2ChromaPosition::try_from(v as u8)
        };
        let top = position(f.ci_chroma_sample_position_top)?;
        let bottom = if scan == Av2ScanType::Progressive {
            top
        } else {
            position(f.ci_chroma_sample_position_bottom)?
        };
        Ok(Self {
            ci_chroma_sample_position_top: top,
            ci_chroma_sample_position_bottom: bottom,
        })
    }
}

/// Explicit sample aspect ratio or the corresponding standard table entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_ci_aspect_ratio", spec = media_standards::AV2, syntax = "5.15", semantics = "6.14")]
pub struct Av2AspectRatio {
    /// Index of the standard ratio or the extended form.
    #[wire(values = Av2AspectRatioIdc)]
    pub ci_aspect_ratio_idc: Av2AspectRatioIdc,
    /// Horizontal sample size in arbitrary units.
    #[wire(domain = Numeric)]
    pub ci_sar_width: u32,
    /// Vertical sample size in the same units.
    #[wire(domain = Numeric)]
    pub ci_sar_height: u32,
}

impl Av2AspectRatio {
    const RATIOS: [(u32, u32); 17] = [
        (0, 0),
        (1, 1),
        (12, 11),
        (10, 11),
        (16, 11),
        (40, 33),
        (24, 11),
        (20, 11),
        (32, 11),
        (80, 33),
        (18, 11),
        (15, 11),
        (64, 33),
        (160, 99),
        (4, 3),
        (3, 2),
        (2, 1),
    ];
    fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        let id = b.try_map_bits(f.ci_aspect_ratio_idc, 8, |v| {
            Av2AspectRatioIdc::try_from(v as u8)
        })?;
        let (ci_sar_width, ci_sar_height) = if id == Av2AspectRatioIdc::Extended {
            (
                bounded_uvlc(b, f.ci_sar_width, "ci_sar_width", u32::MAX - 1)?,
                bounded_uvlc(b, f.ci_sar_height, "ci_sar_height", u32::MAX - 1)?,
            )
        } else {
            Self::RATIOS[usize::from(id.as_u8())]
        };
        Ok(Self {
            ci_aspect_ratio_idc: id,
            ci_sar_width,
            ci_sar_height,
        })
    }

    /// Either dimension equal to zero leaves the ratio unspecified (§6.14).
    pub fn ratio(self) -> Option<(u32, u32)> {
        (self.ci_sar_width != 0 && self.ci_sar_height != 0)
            .then_some((self.ci_sar_width, self.ci_sar_height))
    }
}

/// A display clock. No timestamp is inferred from the presence of a clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_timing_info", spec = media_standards::AV2, syntax = "5.4.12", semantics = "6.4.12")]
#[wire_transient(equal_picture_interval, domain = Flag, doc = "An explicit constant interval follows.")]
pub struct Av2TimingInfo {
    /// Clock units per display tick.
    #[wire(domain = Numeric)]
    pub num_units_in_display_tick: NonZeroU32,
    /// Clock units per second.
    #[wire(domain = Numeric)]
    pub time_scale: NonZeroU32,
    /// Output picture interval in display ticks minus one, if constant.
    #[wire(domain = Numeric)]
    pub num_ticks_per_picture_minus_1: Option<u32>,
}

impl Av2TimingInfo {
    fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        let mut nonzero = |field: FieldSpec| {
            b.try_map_bits(field, 32, |v| {
                NonZeroU32::new(v as u32)
                    .ok_or_else(|| Av2CodecError::invalid(field.descriptor().name, v))
            })
        };
        let num_units_in_display_tick = nonzero(f.num_units_in_display_tick)?;
        let time_scale = nonzero(f.time_scale)?;
        let num_ticks_per_picture_minus_1 = b
            .bit(f.equal_picture_interval)?
            .then(|| {
                bounded_uvlc(
                    b,
                    f.num_ticks_per_picture_minus_1,
                    "num_ticks_per_picture_minus_1",
                    u32::MAX - 1,
                )
            })
            .transpose()?;
        Ok(Self {
            num_units_in_display_tick,
            time_scale,
            num_ticks_per_picture_minus_1,
        })
    }
}

/// One layer's signalled content parameters. Absent fields remain distinct
/// from explicit values, including explicit "unspecified" values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "content_interpretation_obu", spec = media_standards::AV2, syntax = "5.15", semantics = "6.14")]
#[wire_transient(
    ci_color_description_present_flag,
    domain = Flag,
    doc = "Presence of colour and range information."
)]
#[wire_transient(
    ci_chroma_sample_position_present_flag,
    domain = Flag,
    doc = "Presence of chroma sampling grid positions."
)]
#[wire_transient(
    ci_aspect_ratio_info_present_flag,
    domain = Flag,
    doc = "Presence of sample aspect ratio information."
)]
#[wire_transient(ci_timing_info_present_flag, domain = Flag, doc = "Presence of a display clock.")]
#[wire_transient(ci_reserved_2bit, domain = Reserved, doc = "Two reserved bits, required to be zero.")]
pub struct Av2ContentInterpretation {
    /// Progressive, interlaced or unspecified picture interpretation.
    #[wire(values = Av2ScanType)]
    pub ci_scan_type_idc: Av2ScanType,
    /// Colour preset or explicit codes and sample range.
    #[wire(domain = Structure)]
    pub color_description: Option<Av2ColorDescription>,
    /// Chroma positions for a frame or a pair of fields.
    #[wire(domain = Structure)]
    pub chroma_positions: Option<Av2ChromaPositions>,
    /// Horizontal and vertical sample aspect ratio.
    #[wire(domain = Structure)]
    pub aspect_ratio: Option<Av2AspectRatio>,
    /// Optional display clock and picture interval.
    #[wire(syntax = "5.4.12", semantics = "6.4.12", domain = Structure)]
    pub timing_info: Option<Av2TimingInfo>,
}

/// The interpretation after a reset (§7.3.8.11). The assembler does not
/// attach a declaration to a frame when only these defaults apply.
impl Default for Av2ContentInterpretation {
    fn default() -> Self {
        Self {
            ci_scan_type_idc: Av2ScanType::Unspecified,
            color_description: None,
            chroma_positions: None,
            aspect_ratio: None,
            timing_info: None,
        }
    }
}

impl Av2ContentInterpretation {
    /// A container's resolved colour has no coded preset or scan mode.
    pub fn from_color(color: Av2Color) -> Self {
        Self {
            color_description: Some(Av2ColorDescription {
                ci_color_description_idc: Av2ColorDescriptionIdc::Explicit,
                explicit: Some(Av2ExplicitColor {
                    ci_color_primaries: color.primaries,
                    ci_transfer_characteristics: color.transfer,
                    ci_matrix_coefficients: color.matrix,
                }),
                ci_full_range_flag: color.full_range,
            }),
            ..Self::default()
        }
    }

    /// External declarations bypass the bit cursor. Enforce its conditional
    /// field constraints before installing a caller-provided value.
    pub(crate) fn validate_external(&self) -> Av2CodecResult<()> {
        if let Some(desc) = self.color_description {
            let id = desc.ci_color_description_idc;
            if (id == Av2ColorDescriptionIdc::Explicit) != desc.explicit.is_some() {
                return Err(Av2CodecError::invalid(
                    "ci_color_description_idc",
                    id.as_u8(),
                ));
            }
            if let Some(explicit) = desc.explicit {
                let transfer = explicit.ci_transfer_characteristics;
                let matrix = explicit.ci_matrix_coefficients;
                if Av2TransferCharacteristics::try_from(transfer.as_u8())? != transfer {
                    return Err(Av2CodecError::invalid(
                        "ci_transfer_characteristics",
                        transfer.as_u8(),
                    ));
                }
                if Av2MatrixCoefficients::try_from(matrix.as_u8())? != matrix {
                    return Err(Av2CodecError::invalid(
                        "ci_matrix_coefficients",
                        matrix.as_u8(),
                    ));
                }
            }
        }
        if let Some(grid) = self.chroma_positions {
            let top = grid.ci_chroma_sample_position_top;
            let bottom = grid.ci_chroma_sample_position_bottom;
            if top == Av2ChromaPosition::Unspecified {
                return Err(Av2CodecError::invalid(
                    "ci_chroma_sample_position_top",
                    top.as_u8(),
                ));
            }
            if bottom == Av2ChromaPosition::Unspecified
                || (self.ci_scan_type_idc == Av2ScanType::Progressive && top != bottom)
            {
                return Err(Av2CodecError::invalid(
                    "ci_chroma_sample_position_bottom",
                    bottom.as_u8(),
                ));
            }
        }
        if let Some(ratio) = self.aspect_ratio {
            let id = ratio.ci_aspect_ratio_idc;
            if id != Av2AspectRatioIdc::Extended
                && Av2AspectRatio::RATIOS[usize::from(id.as_u8())]
                    != (ratio.ci_sar_width, ratio.ci_sar_height)
            {
                return Err(Av2CodecError::invalid("ci_aspect_ratio_idc", id.as_u8()));
            }
        }
        if self
            .timing_info
            .and_then(|clock| clock.num_ticks_per_picture_minus_1)
            == Some(u32::MAX)
        {
            return Err(Av2CodecError::invalid(
                "num_ticks_per_picture_minus_1",
                u32::MAX,
            ));
        }
        Ok(())
    }

    pub(crate) fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        let scan = b.try_map_bits(f.ci_scan_type_idc, 2, |v| Av2ScanType::try_from(v as u8))?;
        let color = b.bit(f.ci_color_description_present_flag)?;
        let chroma = b.bit(f.ci_chroma_sample_position_present_flag)?;
        let aspect = b.bit(f.ci_aspect_ratio_info_present_flag)?;
        let timing = b.bit(f.ci_timing_info_present_flag)?;
        b.try_map_bits(f.ci_reserved_2bit, 2, |v| {
            (v == 0)
                .then_some(())
                .ok_or_else(|| Av2CodecError::invalid("ci_reserved_2bit", v))
        })?;
        Ok(Self {
            ci_scan_type_idc: scan,
            color_description: color.then(|| Av2ColorDescription::parse(b)).transpose()?,
            chroma_positions: chroma
                .then(|| Av2ChromaPositions::parse(b, scan))
                .transpose()?,
            aspect_ratio: aspect.then(|| Av2AspectRatio::parse(b)).transpose()?,
            timing_info: timing
                .then(|| b.scope(f.timing_info, Av2TimingInfo::parse))
                .transpose()?,
        })
    }

    /// No coded colour is asserted when the description is absent or reserved.
    pub fn color(&self) -> Option<Av2Color> {
        self.color_description.as_ref()?.color()
    }
}
