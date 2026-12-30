//! Referenced adaptation parameters, §§7.3.2.6 and 7.3.2.18–20.
//! No filter application, matrix reconstruction or sample processing.
use super::{extension_bits, se_range};
use crate::{
    VvcApsPrefix, VvcApsType, VvcCodecError, VvcCodecResult,
    params::{bounded_bits, bounded_ue},
    syntax::trailing_bits,
};
use wire_codec::{BitCursor, ByteCursor, RbspByteCursor, StructSchema, WireInspect, WireSchema};

const ALF_CLASSES: u8 = 25;
const ALF_LUMA_COEFFS: u32 = 12;
const ALF_CHROMA_COEFFS: u32 = 6;
const ALF_CC_COEFFS: u32 = 7;
const ALF_MAX_ABS: u8 = 128;
const LMCS_BINS: u8 = 16;

/// One parsed APS. The NAL-level prefix alone never proves that an APS
/// provides the luma, chroma or cross-component filter requested by a slice.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "adaptation_parameter_set_rbsp", spec = media_standards::H266_V4, syntax = "7.3.2.6", semantics = "7.4.3.6")]
#[wire_scope(rbsp, doc = "Adaptation parameter set RBSP.")]
#[wire_opaque(aps_extension_data_flag, doc = "Reserved APS extension data bits.")]
pub struct VvcAdaptationParameters {
    #[wire(skip)]
    pub prefix: VvcApsPrefix,
    #[wire(skip)]
    pub data: VvcApsData,
    /// Additional APS extension data may follow when set.
    #[wire(domain = Flag)]
    pub aps_extension_flag: bool,
    #[wire(skip)]
    pub extension_data_bits: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VvcApsData {
    Alf(Box<VvcAlfData>),
    Lmcs(VvcLmcsData),
    Scaling(Vec<VvcScalingList>),
}

impl WireInspect for VvcAdaptationParameters {
    type Error = VvcCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(c: &mut C) -> VvcCodecResult<Self> {
        c.rbsp_bits(Self::F.rbsp, c.remaining(), Self::decode)
    }
}

impl VvcAdaptationParameters {
    fn decode(b: &mut impl RbspByteCursor) -> VvcCodecResult<Self> {
        let prefix = b.scope(VvcApsPrefix::SCHEMA.root, VvcApsPrefix::decode)?;
        Self::decode_tail(b, prefix)
    }

    pub(super) fn decode_tail(
        b: &mut impl RbspByteCursor,
        prefix: VvcApsPrefix,
    ) -> VvcCodecResult<Self> {
        let chroma = prefix.aps_chroma_present_flag;
        let data = match prefix.aps_params_type {
            VvcApsType::Alf => VvcApsData::Alf(Box::new(
                b.scope(VvcAlfData::SCHEMA.root, |b| VvcAlfData::decode(b, chroma))?,
            )),
            VvcApsType::Lmcs => VvcApsData::Lmcs(
                b.scope(VvcLmcsData::SCHEMA.root, |b| VvcLmcsData::decode(b, chroma))?,
            ),
            VvcApsType::Scaling => {
                let mut lists = Vec::new();
                for id in 0..28 {
                    if chroma || id % 3 == 2 || id == 27 {
                        lists.push(b.scope_indexed(
                            VvcScalingList::SCHEMA.root,
                            u32::from(id),
                            |b| VvcScalingList::decode(b, id),
                        )?);
                    }
                }
                VvcApsData::Scaling(lists)
            }
            VvcApsType::Reserved(_) => return Err(VvcCodecError::unsupported("reserved APS type")),
        };
        let aps_extension_flag = b.bit(Self::F.aps_extension_flag)?;
        let extension_data_bits = if aps_extension_flag {
            extension_bits(b, Self::F.aps_extension_data_flag)?
        } else {
            0
        };
        trailing_bits(b)?;
        Ok(Self {
            prefix,
            data,
            aps_extension_flag,
            extension_data_bits,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "lmcs_data", spec = media_standards::H266_V4, syntax = "7.3.2.19", semantics = "7.4.3.19")]
#[wire_scope(bin, doc = "LMCS bin.")]
pub struct VvcLmcsData {
    /// First mapped bin.
    #[wire(domain = Numeric)]
    pub lmcs_min_bin_idx: u8,
    /// Difference from the last possible bin.
    #[wire(domain = Numeric)]
    pub lmcs_delta_max_bin_idx: u8,
    /// Number of bits in a codeword magnitude minus one.
    #[wire(domain = Numeric)]
    pub lmcs_delta_cw_prec_minus1: u8,
    /// Coded magnitudes for the active bins.
    #[wire(domain = Numeric)]
    pub lmcs_delta_abs_cw: Vec<u16>,
    /// Set for a negative codeword delta and clear for a positive one.
    #[wire(domain = Flag)]
    pub lmcs_delta_sign_cw_flag: Vec<Option<bool>>,
    /// Magnitude of the chroma residual scaling offset.
    #[wire(domain = Numeric)]
    pub lmcs_delta_abs_crs: Option<u8>,
    /// Set for a negative chroma offset and clear for a positive one.
    #[wire(domain = Flag)]
    pub lmcs_delta_sign_crs_flag: Option<bool>,
}

impl VvcLmcsData {
    /// §7.4.3.19, equations (93)–(99). The same APS can be stored across
    /// sequence changes. Only its use by a picture depends on the bit depth.
    pub(super) fn check_depth(&self, bit_depth: u8) -> Result<(), &'static str> {
        if self.lmcs_delta_cw_prec_minus1 > bit_depth - 2 {
            return Err("LMCS precision exceeds sequence bit depth");
        }
        let signed = |value: i32, sign: Option<bool>| {
            if sign == Some(true) { -value } else { value }
        };
        let chroma_delta = signed(
            i32::from(self.lmcs_delta_abs_crs.unwrap_or(0)),
            self.lmcs_delta_sign_crs_flag,
        );
        let levels = 1_i32 << bit_depth;
        let nominal = levels / i32::from(LMCS_BINS);
        let widths = (nominal >> 3)..(nominal << 3);
        let step = 1_i32 << (bit_depth - 5);
        let mut pivot = 0;
        for (&magnitude, &sign) in self
            .lmcs_delta_abs_cw
            .iter()
            .zip(&self.lmcs_delta_sign_cw_flag)
        {
            let width = nominal + signed(i32::from(magnitude), sign);
            if !widths.contains(&width) || !widths.contains(&(width + chroma_delta)) {
                return Err("LMCS codeword width outside sequence range");
            }
            let next = pivot + width;
            if next >= levels {
                return Err("LMCS codeword sum exceeds sequence range");
            }
            if pivot % step != 0 && pivot / step == next / step {
                return Err("LMCS pivots lie in the same quantization interval");
            }
            pivot = next;
        }
        Ok(())
    }

    fn decode(b: &mut impl BitCursor, chroma: bool) -> VvcCodecResult<Self> {
        let f = &Self::F;
        let lmcs_min_bin_idx = bounded_ue(b, f.lmcs_min_bin_idx, LMCS_BINS - 1)?;
        let lmcs_delta_max_bin_idx = bounded_ue(
            b,
            f.lmcs_delta_max_bin_idx,
            LMCS_BINS - 1 - lmcs_min_bin_idx,
        )?;
        let lmcs_delta_cw_prec_minus1 = bounded_ue(b, f.lmcs_delta_cw_prec_minus1, 14)?;
        let mut lmcs_delta_abs_cw = Vec::new();
        let mut lmcs_delta_sign_cw_flag = Vec::new();
        for i in lmcs_min_bin_idx..LMCS_BINS - lmcs_delta_max_bin_idx {
            b.scope_indexed(f.bin, u32::from(i), |b| {
                let value = b.u16_bits(
                    f.lmcs_delta_abs_cw,
                    u32::from(lmcs_delta_cw_prec_minus1) + 1,
                )?;
                lmcs_delta_abs_cw.push(value);
                lmcs_delta_sign_cw_flag.push(
                    (value > 0)
                        .then(|| b.bit(f.lmcs_delta_sign_cw_flag))
                        .transpose()?,
                );
                Ok::<_, VvcCodecError>(())
            })?;
        }
        let lmcs_delta_abs_crs = chroma
            .then(|| b.u8_bits(f.lmcs_delta_abs_crs, 3))
            .transpose()?;
        let lmcs_delta_sign_crs_flag = (lmcs_delta_abs_crs.unwrap_or(0) != 0)
            .then(|| b.bit(f.lmcs_delta_sign_crs_flag))
            .transpose()?;
        Ok(Self {
            lmcs_min_bin_idx,
            lmcs_delta_max_bin_idx,
            lmcs_delta_cw_prec_minus1,
            lmcs_delta_abs_cw,
            lmcs_delta_sign_cw_flag,
            lmcs_delta_abs_crs,
            lmcs_delta_sign_crs_flag,
        })
    }
}

// Each column of Table 8 has the same exponent offset for every BitDepth.
// The APS alone does not establish the sample bit depth of a referencing SPS.
wire_codec::value_table! {
    AlfClipIndex, "vvc.alf_clip_idx", media_standards::H266_V4, "Table 8",
    [
        (Exact(0), Assigned, "2^BitDepth", "Clip at the full sample range."),
        (Exact(1), Assigned, "2^(BitDepth - 3)", "Clip at one eighth of the full sample range."),
        (Exact(2), Assigned, "2^(BitDepth - 5)", "Clip at one thirty-second of the full sample range."),
        (Exact(3), Assigned, "2^(BitDepth - 7)", "Clip at one 128th of the full sample range."),
    ]
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "alf_data", spec = media_standards::H266_V4, syntax = "7.3.2.18", semantics = "7.4.3.18")]
#[wire_scope(class, doc = "Luma filter class.")]
#[wire_scope(luma_filter, doc = "One luma filter.")]
#[wire_scope(luma_clips, doc = "One luma filter clipping table.")]
#[wire_scope(chroma_filter, doc = "One alternative chroma filter.")]
#[wire_scope(cc_cb, doc = "One cross-component Cb filter.")]
#[wire_scope(cc_cr, doc = "One cross-component Cr filter.")]
#[wire_scope(coefficient, doc = "Filter tap in coding order.")]
#[wire_scope(clip, doc = "Clipping value in coding order.")]
#[wire_transient(
    alf_luma_num_filters_signalled_minus1,
    domain = Numeric,
    doc = "Number of luma filters minus one."
)]
#[wire_transient(
    alf_chroma_num_alt_filters_minus1,
    domain = Numeric,
    doc = "Number of alternative chroma filters minus one."
)]
#[wire_transient(
    alf_cc_cb_filters_signalled_minus1,
    domain = Numeric,
    doc = "Number of cross-component Cb filters minus one."
)]
#[wire_transient(
    alf_cc_cr_filters_signalled_minus1,
    domain = Numeric,
    doc = "Number of cross-component Cr filters minus one."
)]
pub struct VvcAlfData {
    /// APS supplies luma filter coefficients.
    #[wire(domain = Flag)]
    pub alf_luma_filter_signal_flag: bool,
    /// APS supplies chroma filter coefficients.
    #[wire(domain = Flag)]
    pub alf_chroma_filter_signal_flag: Option<bool>,
    /// APS supplies cross-component Cb filter coefficients.
    #[wire(domain = Flag)]
    pub alf_cc_cb_filter_signal_flag: Option<bool>,
    /// APS supplies cross-component Cr filter coefficients.
    #[wire(domain = Flag)]
    pub alf_cc_cr_filter_signal_flag: Option<bool>,
    /// Allow nonlinear luma filtering when set, require linear filtering when clear.
    #[wire(domain = Flag)]
    pub alf_luma_clip_flag: Option<bool>,
    /// Index of the selected filter per luma class.
    #[wire(domain = Numeric)]
    pub alf_luma_coeff_delta_idx: Vec<u8>,
    /// Luma coefficient magnitudes in filter and tap order.
    #[wire(domain = Numeric)]
    pub alf_luma_coeff_abs: Vec<u8>,
    /// Set for a negative luma coefficient and clear for a positive one.
    #[wire(domain = Flag)]
    pub alf_luma_coeff_sign: Vec<Option<bool>>,
    /// Select the luma clipping threshold for the active sample bit depth.
    #[wire(values = AlfClipIndex)]
    pub alf_luma_clip_idx: Vec<u8>,
    /// Use nonlinear chroma filtering when set and linear filtering when clear.
    #[wire(domain = Flag)]
    pub alf_chroma_clip_flag: Option<bool>,
    /// Chroma coefficient magnitudes in filter and tap order.
    #[wire(domain = Numeric)]
    pub alf_chroma_coeff_abs: Vec<u8>,
    /// Set for a negative chroma coefficient and clear for a positive one.
    #[wire(domain = Flag)]
    pub alf_chroma_coeff_sign: Vec<Option<bool>>,
    /// Select the chroma clipping threshold for the active sample bit depth.
    #[wire(values = AlfClipIndex)]
    pub alf_chroma_clip_idx: Vec<u8>,
    /// A mapped Cb magnitude of zero gives zero, otherwise the magnitude is 2^(value - 1).
    #[wire(domain = Numeric)]
    pub alf_cc_cb_mapped_coeff_abs: Vec<u8>,
    /// Set for a negative cross-component Cb coefficient and clear for a positive one.
    #[wire(domain = Flag)]
    pub alf_cc_cb_coeff_sign: Vec<Option<bool>>,
    /// A mapped Cr magnitude of zero gives zero, otherwise the magnitude is 2^(value - 1).
    #[wire(domain = Numeric)]
    pub alf_cc_cr_mapped_coeff_abs: Vec<u8>,
    /// Set for a negative cross-component Cr coefficient and clear for a positive one.
    #[wire(domain = Flag)]
    pub alf_cc_cr_coeff_sign: Vec<Option<bool>>,
}

impl VvcAlfData {
    fn decode(b: &mut impl BitCursor, chroma: bool) -> VvcCodecResult<Self> {
        let f = &Self::F;
        let luma = b.bit(f.alf_luma_filter_signal_flag)?;
        let colour = chroma
            .then(|| b.bit(f.alf_chroma_filter_signal_flag))
            .transpose()?;
        let cb = chroma
            .then(|| b.bit(f.alf_cc_cb_filter_signal_flag))
            .transpose()?;
        let cr = chroma
            .then(|| b.bit(f.alf_cc_cr_filter_signal_flag))
            .transpose()?;
        if !luma && ![colour, cb, cr].contains(&Some(true)) {
            return Err(VvcCodecError::picture("ALF APS signals no filters"));
        }
        let mut indices = Vec::new();
        let mut luma_abs = Vec::new();
        let mut luma_sign = Vec::new();
        let mut luma_clip = Vec::new();
        let alf_luma_clip_flag = luma.then(|| b.bit(f.alf_luma_clip_flag)).transpose()?;
        if luma {
            let n = bounded_ue(b, f.alf_luma_num_filters_signalled_minus1, ALF_CLASSES - 1)?;
            if n > 0 {
                for i in 0..ALF_CLASSES {
                    indices.push(b.scope_indexed(f.class, u32::from(i), |b| {
                        bounded_bits(b, f.alf_luma_coeff_delta_idx, n.ilog2() + 1, n)
                    })?);
                }
            }
            for i in 0..=n {
                b.scope_indexed(f.luma_filter, u32::from(i), |b| {
                    Self::coefficients(
                        b,
                        ALF_LUMA_COEFFS,
                        f.alf_luma_coeff_abs,
                        f.alf_luma_coeff_sign,
                        &mut luma_abs,
                        &mut luma_sign,
                    )
                })?;
            }
            if alf_luma_clip_flag == Some(true) {
                for i in 0..=n {
                    b.scope_indexed(f.luma_clips, u32::from(i), |b| {
                        Self::clips(b, ALF_LUMA_COEFFS, f.alf_luma_clip_idx, &mut luma_clip)
                    })?;
                }
            }
        }
        let mut chroma_abs = Vec::new();
        let mut chroma_sign = Vec::new();
        let mut chroma_clip = Vec::new();
        let alf_chroma_clip_flag = (colour == Some(true))
            .then(|| b.bit(f.alf_chroma_clip_flag))
            .transpose()?;
        if colour == Some(true) {
            let n = bounded_ue(b, f.alf_chroma_num_alt_filters_minus1, 7)?;
            for i in 0..=n {
                b.scope_indexed(f.chroma_filter, u32::from(i), |b| {
                    Self::coefficients(
                        b,
                        ALF_CHROMA_COEFFS,
                        f.alf_chroma_coeff_abs,
                        f.alf_chroma_coeff_sign,
                        &mut chroma_abs,
                        &mut chroma_sign,
                    )?;
                    if alf_chroma_clip_flag == Some(true) {
                        Self::clips(
                            b,
                            ALF_CHROMA_COEFFS,
                            f.alf_chroma_clip_idx,
                            &mut chroma_clip,
                        )?;
                    }
                    Ok::<_, VvcCodecError>(())
                })?;
            }
        }
        let mut cb_abs = Vec::new();
        let mut cb_sign = Vec::new();
        let mut cr_abs = Vec::new();
        let mut cr_sign = Vec::new();
        for (signal, count, scope, abs, sign, values, signs) in [
            (
                cb,
                f.alf_cc_cb_filters_signalled_minus1,
                f.cc_cb,
                f.alf_cc_cb_mapped_coeff_abs,
                f.alf_cc_cb_coeff_sign,
                &mut cb_abs,
                &mut cb_sign,
            ),
            (
                cr,
                f.alf_cc_cr_filters_signalled_minus1,
                f.cc_cr,
                f.alf_cc_cr_mapped_coeff_abs,
                f.alf_cc_cr_coeff_sign,
                &mut cr_abs,
                &mut cr_sign,
            ),
        ] {
            if signal == Some(true) {
                let n = bounded_ue(b, count, 3)?;
                for i in 0..=n {
                    b.scope_indexed(scope, u32::from(i), |b| {
                        Self::coefficients(b, ALF_CC_COEFFS, abs, sign, values, signs)
                    })?;
                }
            }
        }
        Ok(Self {
            alf_luma_filter_signal_flag: luma,
            alf_chroma_filter_signal_flag: colour,
            alf_cc_cb_filter_signal_flag: cb,
            alf_cc_cr_filter_signal_flag: cr,
            alf_luma_clip_flag,
            alf_luma_coeff_delta_idx: indices,
            alf_luma_coeff_abs: luma_abs,
            alf_luma_coeff_sign: luma_sign,
            alf_luma_clip_idx: luma_clip,
            alf_chroma_clip_flag,
            alf_chroma_coeff_abs: chroma_abs,
            alf_chroma_coeff_sign: chroma_sign,
            alf_chroma_clip_idx: chroma_clip,
            alf_cc_cb_mapped_coeff_abs: cb_abs,
            alf_cc_cb_coeff_sign: cb_sign,
            alf_cc_cr_mapped_coeff_abs: cr_abs,
            alf_cc_cr_coeff_sign: cr_sign,
        })
    }

    fn coefficients(
        b: &mut impl BitCursor,
        n: u32,
        magnitude: wire_codec::FieldSpec,
        sign: wire_codec::FieldSpec,
        values: &mut Vec<u8>,
        signs: &mut Vec<Option<bool>>,
    ) -> VvcCodecResult<()> {
        for i in 0..n {
            b.scope_indexed(Self::F.coefficient, i, |b| {
                let value = if n == ALF_CC_COEFFS {
                    b.u8_bits(magnitude, 3)?
                } else {
                    bounded_ue(b, magnitude, ALF_MAX_ABS)?
                };
                let negative = (value != 0).then(|| b.bit(sign)).transpose()?;
                if value == ALF_MAX_ABS && negative != Some(true) {
                    return Err(b.field_error(
                        sign,
                        VvcCodecError::picture("positive ALF coefficient exceeds 127"),
                    ));
                }
                values.push(value);
                signs.push(negative);
                Ok(())
            })?;
        }
        Ok(())
    }

    fn clips(
        b: &mut impl BitCursor,
        n: u32,
        field: wire_codec::FieldSpec,
        out: &mut Vec<u8>,
    ) -> VvcCodecResult<()> {
        for i in 0..n {
            out.push(b.scope_indexed(Self::F.clip, i, |b| b.u8_bits(field, 2))?);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "scaling_list_data", spec = media_standards::H266_V4, syntax = "7.3.2.20", semantics = "7.4.3.20")]
#[wire_scope(coefficient, doc = "Coded scaling coefficient in diagonal scan order.")]
pub struct VvcScalingList {
    #[wire(skip)]
    pub id: u8,
    /// Copy the reference scaling list when set, otherwise signal the prediction mode.
    #[wire(domain = Flag)]
    pub scaling_list_copy_mode_flag: bool,
    /// Predict from a reference scaling list when set, otherwise signal coefficients explicitly.
    #[wire(domain = Flag)]
    pub scaling_list_pred_mode_flag: Option<bool>,
    /// Difference between current and reference indices, or zero for the flat predictor of 16.
    #[wire(domain = Numeric)]
    pub scaling_list_pred_id_delta: Option<u8>,
    /// DC coefficient for large matrices.
    #[wire(domain = Numeric)]
    pub scaling_list_dc_coef: Option<i32>,
    /// Coefficient deltas in transmission order.
    #[wire(domain = Numeric)]
    pub scaling_list_delta_coef: Vec<i32>,
}

impl VvcScalingList {
    fn decode(b: &mut impl BitCursor, id: u8) -> VvcCodecResult<Self> {
        let f = &Self::F;
        let copy = b.bit(f.scaling_list_copy_mode_flag)?;
        let pred = (!copy)
            .then(|| b.bit(f.scaling_list_pred_mode_flag))
            .transpose()?;
        let (base, coefficients) = match id {
            0..=1 => (0, 4),
            2..=7 => (2, 16),
            8..=25 => (8, 64),
            _ => (8, 48), // all except the bottom-right 4x4 quadrant
        };
        let delta = ((copy || pred == Some(true)) && id != base)
            .then(|| bounded_ue(b, f.scaling_list_pred_id_delta, id - base))
            .transpose()?;
        let dc = (!copy && id > 13)
            .then(|| se_range(b, f.scaling_list_dc_coef, -128, 127))
            .transpose()?;
        let mut values = Vec::new();
        if !copy {
            for i in 0..coefficients {
                values.push(b.scope_indexed(f.coefficient, i, |b| {
                    se_range(b, f.scaling_list_delta_coef, -128, 127)
                })?);
            }
        }
        Ok(Self {
            id,
            scaling_list_copy_mode_flag: copy,
            scaling_list_pred_mode_flag: pred,
            scaling_list_pred_id_delta: delta,
            scaling_list_dc_coef: dc,
            scaling_list_delta_coef: values,
        })
    }
}
