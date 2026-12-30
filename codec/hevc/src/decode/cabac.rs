//! H.265 §9.3. The arithmetic registers belong to one substream. Only the
//! probabilities, Rice state and palette predictor cross substream boundaries.
//!
//! An arithmetic bin may be decided without consuming any additional input.
//! The preload owns the first nine bits. Thereafter, each decoded bin or
//! bypass suffix owns exactly the physical bits consumed to refill its range.

use bytes::Bytes;
use wire_codec::{
    ArithmeticTrace, BitCoding, BitCursor, BitPos, BitRead, FieldSpec, ScopeSpec, SyntaxValue,
    WireCodecError, WireSchema,
    inspect::{OwnedRbspBitReader, TracedBitSource},
};

use super::{DecodeError, Result};
use crate::slice::SliceType;

pub(super) struct Input {
    bits: OwnedRbspBitReader<Bytes>,
    pub trace: ArithmeticTrace,
    last: FieldSpec,
}

impl Input {
    pub fn new(bytes: Bytes, trace: ArithmeticTrace) -> Self {
        Self {
            bits: OwnedRbspBitReader::new(bytes),
            trace,
            last: Syntax::F.ivl_offset,
        }
    }

    pub fn position(&self) -> BitPos {
        self.bits.wire_pos(0)
    }
    pub fn consumed(&self) -> u32 {
        self.bits.logical_bits_read()
    }
    pub fn has_bits(&self, count: usize) -> bool {
        self.bits.has_bits(count)
    }

    #[inline]
    fn read(&mut self, field: FieldSpec, count: u32, coding: BitCoding) -> Result<u64> {
        self.bits.bits(field, count).map_err(|error| {
            self.trace.field(
                field,
                SyntaxValue::Incomplete,
                coding,
                self.position().to_wire_bits() as usize,
                true,
            );
            error.into()
        })
    }

    #[inline]
    fn record(&mut self, field: FieldSpec, value: SyntaxValue) {
        self.last = field;
        self.trace
            .symbol(field, value, self.position().to_wire_bits() as usize, false);
    }

    pub fn raw(&mut self, field: FieldSpec, count: u32) -> Result<u16> {
        let coding = BitCoding::Bits(count as u8);
        let value = self.read(field, count, coding)?;
        self.last = field;
        self.trace.field(
            field,
            SyntaxValue::UInt(value),
            coding,
            self.position().to_wire_bits() as usize,
            false,
        );
        Ok(value as u16)
    }

    pub fn zero(&mut self, field: FieldSpec, count: u32, reason: &'static str) -> Result<()> {
        if self.raw(field, count)? != 0 {
            self.trace.invalid(field, reason);
            return Err(WireCodecError::InvalidData(reason).into());
        }
        Ok(())
    }

    pub fn invalid(&mut self, reason: &'static str) {
        self.trace.invalid(self.last, reason);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Probability {
    state: u8,
    mps: bool,
}

impl Probability {
    fn init(value: u8, qp: i8) -> Self {
        let slope = 5 * i16::from(value >> 4) - 45;
        let offset = 8 * i16::from(value & 15) - 16;
        let p = (((slope * i16::from(qp.clamp(0, 51))) >> 4) + offset).clamp(1, 126) as u8;
        Self {
            state: if p < 64 { 63 - p } else { p - 64 },
            mps: p >= 64,
        }
    }
}

// Give each syntax element its own fixed-sized model array, initialized and
// addressed by its name. Shared contexts use explicit aliases below.
macro_rules! contexts {
    ($(#[wire(semantics = $clause:literal, doc = $summary:literal $(, $option:meta)* $(,)?)]
        $name:ident : $n:literal => $values:expr;)*) => {
        #[derive(WireSchema)]
        #[wire(id = "hevc_cabac_decision", spec = media_standards::H265_V11, semantics = "9.3")]
        $(#[wire_transient($name, semantics = $clause, doc = $summary $(, $option)*)])*
        struct Decision;

        #[cfg(test)]
        const DECISION_FIELDS: &[(&str, FieldSpec, &str, &str)] = &[
            $((stringify!($name), Decision::F.$name, $clause, $summary),)*
        ];

        #[derive(Clone, Debug, PartialEq, Eq)]
        pub(in crate::decode) struct Models {
            $(pub(super) $name: [Probability; $n],)*
            pub(in crate::decode) rice: [u8; 4],
            pub(in crate::decode) palette: Vec<[u16; 3]>,
        }

        impl Models {
            pub(in crate::decode) fn new(ty: SliceType, swap: bool, qp: i8) -> Self {
                let t = match ty {
                    SliceType::I => 0,
                    SliceType::P => 1 + usize::from(swap),
                    SliceType::B => 2 - usize::from(swap),
                };
                Self {
                    $($name: $values[t].map(|v| Probability::init(v, qp)),)*
                    rice: [0; 4],
                    palette: Vec::new(),
                }
            }
        }

        impl Cabac<'_> {
            $(
                #[inline]
                pub(in crate::decode) fn $name(&mut self, inc: usize) -> Result<bool> {
                    self.arithmetic.decision(self.reader, &mut self.models.$name[inc], Decision::F.$name)
                }
            )*
        }
    }
}

mod tables;
pub(super) use tables::Models;
use tables::{LPS_RANGE, NEXT_LPS};

// The trace records the suffix after the enabling bin, not the complete
// SaoTypeIdx (1 or 2). The same suffix applies to luma and chroma.
wire_codec::value_table! {
    SaoTypeSuffix, "hevc.sao_type_suffix", media_standards::H265_V11, "9.3.3",
    [
        (Exact(0), Assigned, "Band offset", "The enabled component uses sample bands (SaoTypeIdx 1)."),
        (Exact(1), Assigned, "Edge offset", "The enabled component uses edge classification (SaoTypeIdx 2)."),
    ]
}

wire_codec::value_table! {
    SaoEdgeClass, "hevc.sao_eo_class", media_standards::H265_V11, "Table 7-9",
    [
        (Exact(0), Assigned, "0 degrees", "Compare the left and right neighbours."),
        (Exact(1), Assigned, "90 degrees", "Compare the neighbours above and below."),
        (Exact(2), Assigned, "135 degrees", "Compare the upper-left and lower-right neighbours."),
        (Exact(3), Assigned, "45 degrees", "Compare the upper-right and lower-left neighbours."),
    ]
}

wire_codec::value_table! {
    AmpSplitSuffix, "hevc.part_mode_suffix", media_standards::H265_V11, "Table 9-45",
    [
        (Exact(0), Assigned, "1:3", "The top or left prediction block occupies one quarter of the coding unit."),
        (Exact(1), Assigned, "3:1", "The top or left prediction block occupies three quarters of the coding unit."),
    ]
}

// In Table 9-46 the leading one selects explicit prediction. Table 8-2
// assigns these two-bit choices before substitution and 4:2:2 adjustment.
wire_codec::value_table! {
    IntraChromaSuffix, "hevc.intra_chroma_pred_mode_suffix", media_standards::H265_V11, "Table 8-2",
    [
        (Exact(0), Assigned, "Planar", "Select planar prediction, or mode 34 if the luma mode is planar."),
        (Exact(1), Assigned, "Vertical", "Select vertical prediction, or mode 34 if the luma mode is vertical."),
        (Exact(2), Assigned, "Horizontal", "Select horizontal prediction, or mode 34 if the luma mode is horizontal."),
        (Exact(3), Assigned, "DC", "Select DC prediction, or mode 34 if the luma mode is DC."),
    ]
}

#[derive(WireSchema)]
#[wire(spec = media_standards::H265_V11, syntax = "7.3.8", semantics = "9.3")]
#[wire(name = "slice_segment_data")]
#[wire_transient(
    substream,
    domain = Structure,
    doc = "Byte-aligned entropy-coded partition for a tile or wavefront row, bounded by slice entry-point offsets."
)]
#[wire_scope(
    coding_tree_unit,
    doc = "SAO parameters and coding quadtree for one coding tree unit, indexed by picture raster-scan CTU address."
)]
#[wire_scope(
    palette_coding,
    syntax = "7.3.8.13",
    semantics = "7.4.9.13",
    doc = "Palette entries, index runs and escape samples of a palette-coded block."
)]
#[wire_scope(
    predictor,
    syntax = "7.3.8.13",
    semantics = "7.4.9.13",
    doc = "One decision about reusing entries from the palette predictor."
)]
#[wire_scope(
    palette_component,
    syntax = "7.3.8.13",
    semantics = "7.4.9.13",
    doc = "New palette values transmitted for one colour component."
)]
#[wire_scope(
    palette_entry,
    syntax = "7.3.8.13",
    semantics = "7.4.9.13",
    doc = "Value of one new palette entry for the current component."
)]
#[wire_scope(
    palette_index,
    syntax = "7.3.8.13",
    semantics = "7.4.9.13",
    doc = "One explicitly coded index in the sequence used by palette runs."
)]
#[wire_scope(
    palette_run,
    syntax = "7.3.8.13",
    semantics = "7.4.9.13",
    doc = "Coding mode and extent of a run of palette indices in scan order."
)]
#[wire_scope(
    palette_escape,
    syntax = "7.3.8.13",
    semantics = "7.4.9.13",
    doc = "One component sample coded separately at an escape index."
)]
#[wire_transient(
    palette_predictor_run,
    domain = Contextual,
    syntax = "7.3.8.13",
    semantics = "7.4.9.13",
    doc = "Exp-Golomb bins of the predictor run. The complete code 0 reuses the next entry, 1 stops reuse and n > 1 skips n − 1 entries before reuse."
)]
#[wire_transient(
    num_signalled_palette_entries,
    domain = Contextual,
    syntax = "7.3.8.13",
    semantics = "7.4.9.13",
    doc = "Exp-Golomb prefix bins and suffix bits giving the number of entries appended after predictor reuse."
)]
#[wire_transient(
    new_palette_entries,
    domain = Numeric,
    syntax = "7.3.8.13",
    semantics = "7.4.9.13",
    doc = "Sample value for one component of a newly transmitted palette entry."
)]
#[wire_transient(
    palette_escape_val_present_flag,
    domain = Flag,
    syntax = "7.3.8.13",
    semantics = "7.4.9.13",
    doc = "Enables a special palette index for samples represented by escape values."
)]
#[wire_transient(
    num_palette_indices_minus1,
    domain = Contextual,
    syntax = "7.3.8.13",
    semantics = "7.4.9.13",
    doc = "Bins of the explicit index count minus one. The palette size and escape flag determine the Rice parameter."
)]
#[wire_transient(
    palette_idx_idc,
    domain = Contextual,
    syntax = "7.3.8.13",
    semantics = "7.4.9.13",
    doc = "Truncated-binary bins selecting a palette or escape index, excluding the predicted index when applicable."
)]
#[wire_transient(
    copy_above_indices_for_final_run_flag,
    domain = Flag,
    syntax = "7.3.8.13",
    semantics = "7.4.9.13",
    doc = "Selects copying from the preceding line for the final run instead of using an explicit index."
)]
#[wire_transient(
    palette_run_prefix,
    domain = Contextual,
    syntax = "7.3.8.13",
    semantics = "7.4.9.13",
    doc = "Bypass continuation of the run-length prefix after five context-coded ones. A zero terminates the prefix."
)]
#[wire_transient(
    palette_run_suffix,
    domain = Contextual,
    syntax = "7.3.8.13",
    semantics = "7.4.9.13",
    doc = "Truncated-binary suffix bits refining the length range selected by the prefix and remaining run capacity."
)]
#[wire_transient(
    palette_escape_val,
    domain = Contextual,
    syntax = "7.3.8.13",
    semantics = "7.4.9.13",
    doc = "Raw component sample in transquant bypass mode, otherwise Exp-Golomb bins of the quantized escape level."
)]
#[wire_scope(
    coding_unit,
    doc = "Prediction and transform syntax for one leaf coding unit, indexed by its top-left 4x4 luma grid position."
)]
#[wire_scope(
    prediction_unit,
    doc = "Intra luma mode selection or inter merge/AMVP motion parameters for one partition, indexed within the coding unit."
)]
#[wire_scope(
    intra_chroma,
    syntax = "7.3.8.5",
    semantics = "7.4.9.5",
    doc = "Intra prediction mode syntax for a chroma prediction block."
)]
#[wire_scope(
    chroma_block,
    syntax = "7.3.8.10",
    semantics = "7.4.9.10",
    doc = "Residual coding syntax for one chroma transform block."
)]
#[wire_scope(
    chroma_cbf,
    syntax = "7.3.8.8",
    semantics = "7.4.9.8",
    doc = "Coded block flag indicating the presence of chroma transform coefficients."
)]
#[wire_scope(
    cross_comp_pred,
    syntax = "7.3.8.12",
    semantics = "7.4.9.12",
    doc = "Scale and sign information used to predict chroma residuals from luma residuals."
)]
#[wire_scope(
    transform_unit,
    doc = "Optional QP deltas and coded residual components for one transform leaf, indexed by its top-left 4x4 luma grid position."
)]
#[wire_scope(
    residual_coding,
    doc = "Transform-skip, RDPCM, and coefficient level syntax for one coded transform block, indexed by plane (0 = Y, 1 = Cb, 2 = Cr)."
)]
#[wire_scope(
    pcm_sample,
    doc = "Single uncompressed PCM sample container, indexed sequentially across luma, Cb, and Cr samples in raster order."
)]
#[wire_transient(
    ivl_offset,
    domain = Numeric,
    doc = "Initial nine-bit CABAC arithmetic offset at the start of a substream or after PCM. Values must be below 510."
)]
#[wire_transient(
    alignment_bit_equal_to_zero,
    domain = Reserved,
    doc = "Zero padding bit after end_of_subset_one_bit aligning an entropy substream to the next byte boundary."
)]
#[wire_transient(
    pcm_alignment_zero_bit,
    domain = Reserved,
    doc = "Zero padding bit after pcm_flag aligning the bitstream to a byte boundary before raw PCM samples."
)]
#[wire_transient(
    rbsp_alignment_zero_bit,
    domain = Reserved,
    doc = "Zero padding bit after slice-segment CABAC termination aligning the slice RBSP to a byte boundary."
)]
#[wire_transient(
    cabac_zero_word,
    domain = Reserved,
    doc = "Optional trailing 16-bit zero word (0x0000) appended after slice RBSP byte alignment."
)]
#[wire_transient(
    pcm_sample_luma,
    domain = Numeric,
    doc = "Uncompressed luma sample coded as raw bits using the SPS PCM luma bit depth."
)]
#[wire_transient(
    pcm_sample_chroma,
    domain = Numeric,
    doc = "Uncompressed Cb or Cr chroma sample coded as raw bits using the SPS PCM chroma bit depth."
)]
#[wire_transient(
    end_of_slice_segment_flag,
    domain = Flag,
    doc = "Terminate-mode CABAC bin after each CTU. 1 terminates the slice segment and 0 continues decoding."
)]
#[wire_transient(
    end_of_subset_one_bit,
    domain = Fixed,
    doc = "CABAC termination bin set to one at the end of a tile or wavefront row substream."
)]
#[wire_transient(
    pcm_flag,
    domain = Flag,
    doc = "Terminate-mode CABAC bin for eligible 2Nx2N intra CUs. 1 selects raw PCM samples followed by a CABAC restart."
)]
#[wire_transient(
    sao_merge_up_flag,
    domain = Flag,
    doc = "Context-coded bin (sharing sao_merge_left_flag context). 1 copies SAO parameters from the above CTU."
)]
#[wire_transient(
    sao_type_idx_chroma,
    domain = Flag,
    doc = "Context-coded first bin of shared Cb/Cr SAO type (sharing sao_type_idx_luma context). 0 disables chroma SAO, 1 enables it."
)]
#[wire_transient(
    sao_type_suffix,
    values = SaoTypeSuffix,
    table = "Table 7-8",
    doc = "Bypass-coded second bin of an active luma or chroma SAO type. 0 selects band offset, 1 selects edge offset."
)]
#[wire_transient(
    sao_offset_abs,
    domain = Contextual,
    doc = "Unary bin of the SAO offset magnitude. Count ones up to the bit-depth limit before applying the PPS scale."
)]
#[wire_transient(
    sao_offset_sign,
    domain = Flag,
    doc = "Bypass-coded sign bit for a nonzero SAO band offset. 0 is positive and 1 is negative."
)]
#[wire_transient(
    sao_band_position,
    domain = Numeric,
    doc = "5-bit bypass-coded starting band index (0..31) for the four consecutive bands in SAO band offset mode."
)]
#[wire_transient(
    sao_eo_class_luma,
    values = SaoEdgeClass,
    doc = "2-bit bypass-coded edge orientation for luma SAO edge offset (0 = 0 deg, 1 = 90 deg, 2 = 135 deg, 3 = 45 deg)."
)]
#[wire_transient(
    sao_eo_class_chroma,
    values = SaoEdgeClass,
    doc = "2-bit bypass-coded edge orientation shared by Cb and Cr in SAO edge offset (0 = 0 deg, 1 = 90 deg, 2 = 135 deg, 3 = 45 deg)."
)]
#[wire_transient(
    part_mode_suffix,
    values = AmpSplitSuffix,
    doc = "Bypass-coded AMP partition bin for non-minimum inter CUs. 0 selects 1/4:3/4 (2NxnU/nLx2N) and 1 selects 3/4:1/4 (2NxnD/nRx2N)."
)]
#[wire_transient(
    mpm_idx,
    domain = Contextual,
    doc = "Unary bin selecting a luma candidate from the neighbour-derived list. The number of leading ones gives the index (0 to 2)."
)]
#[wire_transient(
    rem_intra_luma_pred_mode,
    domain = Numeric,
    doc = "5-bit bypass-coded index (0..31) selecting among the 32 intra luma modes outside the MPM list when prev_intra_luma_pred_flag is 0."
)]
#[wire_transient(
    intra_chroma_pred_mode_suffix,
    values = IntraChromaSuffix,
    table = "Table 9-46",
    doc = "Explicit chroma prediction choice before luma mode collision substitution and the 4:2:2 direction adjustment."
)]
#[wire_transient(
    merge_idx_suffix,
    domain = Contextual,
    doc = "Unary continuation of merge_idx after the first one. Each one advances to the next candidate up to the slice limit."
)]
#[wire_transient(
    ref_idx_l1,
    domain = Contextual,
    doc = "First two unary bins of the list-1 reference index. Each one advances a slot, with higher bins carried by ref_idx_suffix."
)]
#[wire_transient(
    ref_idx_suffix,
    domain = Contextual,
    doc = "Continuation of either reference index from slot two onwards. One advances a slot and zero selects the current slot."
)]
#[wire_transient(
    mvp_l1_flag,
    domain = Flag,
    doc = "Context-coded bin (sharing mvp_l0_flag context) selecting candidate 0 or 1 from the list-1 AMVP predictor list."
)]
#[wire_transient(
    abs_mvd_greater1_flag,
    domain = Flag,
    doc = "Context-coded bin (using abs_mvd_greater0_flag context 1) for a nonzero MVD component. 1 indicates magnitude >= 2 and precedes abs_mvd_minus2."
)]
#[wire_transient(
    abs_mvd_minus2,
    domain = Contextual,
    doc = "Order-1 Exp-Golomb prefix bins and suffix giving the motion vector difference magnitude minus two."
)]
#[wire_transient(
    mvd_sign_flag,
    domain = Flag,
    doc = "Bypass-coded sign bit for a nonzero MVD component. 0 is positive and 1 is negative."
)]
#[wire_transient(
    cbf_cr,
    domain = Flag,
    doc = "Context-coded bin indexed by transform depth (sharing cbf_cb contexts). 1 indicates nonzero Cr coefficients in this transform subtree."
)]
#[wire_transient(
    cu_qp_delta_abs_suffix,
    domain = Contextual,
    doc = "Order-0 Exp-Golomb bins giving the CU QP delta magnitude above the five signalled prefix ones."
)]
#[wire_transient(
    cu_qp_delta_sign_flag,
    domain = Flag,
    doc = "Bypass-coded sign bit for a nonzero CU luma QP delta. 0 is positive and 1 is negative."
)]
#[wire_transient(
    last_sig_coeff_x_suffix,
    domain = Numeric,
    doc = "Bypass-coded fixed-length suffix of (prefix >> 1) - 1 bits refining the last significant coefficient X coordinate (swapped with Y in vertical scan) when prefix > 3."
)]
#[wire_transient(
    last_sig_coeff_y_suffix,
    domain = Numeric,
    doc = "Bypass-coded fixed-length suffix of (prefix >> 1) - 1 bits refining the last significant coefficient Y coordinate (swapped with X in vertical scan) when prefix > 3."
)]
#[wire_transient(
    coeff_sign_flag,
    domain = Bitmask,
    doc = "Packed signs in reverse scan order, most significant bit first. One means negative. Sign hiding omits the last sign."
)]
#[wire_transient(
    coeff_abs_level_remaining,
    domain = Contextual,
    doc = "Bins of the coefficient magnitude remainder. The adaptive Rice parameter and prefix determine the suffix width."
)]
pub(super) struct Syntax;

#[derive(Debug, Default)]
pub(super) struct Registers {
    range: u16,
    offset: u16,
    last: bool,
}

impl Registers {
    fn init(&mut self, reader: &mut Input) -> Result<()> {
        self.range = 510;
        self.offset = reader.raw(Syntax::F.ivl_offset, 9)?;
        if self.offset >= 510 {
            let reason = "HEVC CABAC initial offset outside range";
            reader.invalid(reason);
            return Err(WireCodecError::InvalidData(reason).into());
        }
        self.last = self.offset & 1 != 0;
        Ok(())
    }

    #[inline]
    fn renormalize(&mut self, reader: &mut Input, field: FieldSpec) -> Result<()> {
        if self.range < 256 {
            let n = self.range.leading_zeros() - 7;
            let bits = reader.read(field, n, BitCoding::Arithmetic)? as u16;
            self.last = bits & 1 != 0;
            self.offset = (self.offset << n) | bits;
            self.range <<= n;
        }
        debug_assert!(self.offset < self.range);
        Ok(())
    }

    #[inline]
    fn decision(
        &mut self,
        reader: &mut Input,
        model: &mut Probability,
        field: FieldSpec,
    ) -> Result<bool> {
        let state = usize::from(model.state);
        let lps = LPS_RANGE[state][usize::from((self.range >> 6) & 3)];
        self.range -= lps;
        let value = if self.offset < self.range {
            model.state = (model.state + 1).min(62);
            model.mps
        } else {
            self.offset -= self.range;
            self.range = lps;
            let value = !model.mps;
            if state == 0 {
                model.mps = value;
            }
            model.state = NEXT_LPS[state];
            value
        };
        self.renormalize(reader, field)?;
        reader.record(field, SyntaxValue::Bool(value));
        Ok(value)
    }
}

pub(super) struct Cabac<'a> {
    pub reader: &'a mut Input,
    pub models: &'a mut Models,
    arithmetic: &'a mut Registers,
}

impl<'a> Cabac<'a> {
    pub fn start(
        reader: &'a mut Input,
        models: &'a mut Models,
        arithmetic: &'a mut Registers,
    ) -> Result<Self> {
        arithmetic.init(reader)?;
        Ok(Self {
            reader,
            models,
            arithmetic,
        })
    }

    pub fn restart(&mut self) -> Result<()> {
        self.arithmetic.init(self.reader)
    }

    pub fn group<T>(
        &mut self,
        scope: ScopeSpec,
        index: usize,
        f: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let group = self.reader.trace.enter(scope, Some(index as u32));
        let result = f(self);
        if let Err(DecodeError::Invalid(message)) = &result {
            self.reader.invalid(message);
        }
        self.reader.trace.exit(group);
        result
    }

    // Both copy flags share the probability, but retain their own wire fields.
    pub fn final_copy(&mut self) -> Result<bool> {
        self.arithmetic.decision(
            self.reader,
            &mut self.models.copy_above_palette_indices_flag[0],
            Syntax::F.copy_above_indices_for_final_run_flag,
        )
    }

    pub fn sao_up(&mut self) -> Result<bool> {
        self.arithmetic.decision(
            self.reader,
            &mut self.models.sao_merge_left_flag[0],
            Syntax::F.sao_merge_up_flag,
        )
    }

    pub fn sao_chroma(&mut self) -> Result<bool> {
        self.arithmetic.decision(
            self.reader,
            &mut self.models.sao_type_idx_luma[0],
            Syntax::F.sao_type_idx_chroma,
        )
    }

    pub fn ref_idx_l1(&mut self, inc: usize) -> Result<bool> {
        self.arithmetic.decision(
            self.reader,
            &mut self.models.ref_idx_l0[inc],
            Syntax::F.ref_idx_l1,
        )
    }

    pub fn mvp_l1_flag(&mut self) -> Result<bool> {
        self.arithmetic.decision(
            self.reader,
            &mut self.models.mvp_l0_flag[0],
            Syntax::F.mvp_l1_flag,
        )
    }

    pub fn abs_mvd_greater1_flag(&mut self) -> Result<bool> {
        self.arithmetic.decision(
            self.reader,
            &mut self.models.abs_mvd_greater0_flag[1],
            Syntax::F.abs_mvd_greater1_flag,
        )
    }

    pub fn cbf_cr(&mut self, inc: usize) -> Result<bool> {
        self.arithmetic
            .decision(self.reader, &mut self.models.cbf_cb[inc], Syntax::F.cbf_cr)
    }

    /// §7.3.8.12, equations 7-79 and 7-80. The scale precedes the
    /// corresponding chroma residual even when its coded block flag is zero.
    pub fn cross_component_scale(&mut self, chroma: usize) -> Result<i8> {
        self.group(Syntax::F.cross_comp_pred, chroma, |c| {
            let mut magnitude = 0;
            while magnitude < 4 && c.log2_res_scale_abs_plus1(4 * chroma + magnitude)? {
                magnitude += 1;
            }
            if magnitude == 0 {
                return Ok(0);
            }
            let scale = 1 << (magnitude - 1);
            Ok(if c.res_scale_sign_flag(chroma)? {
                -scale
            } else {
                scale
            })
        })
    }

    /// Bypass bins are the quotient in a fixed-range division (§9.3.4.3.4).
    pub fn bins(&mut self, field: FieldSpec, n: u32) -> Result<u32> {
        if n == 0 {
            return Ok(0);
        }
        let input = self.reader.read(field, n, BitCoding::Arithmetic)?;
        let numerator = (u64::from(self.arithmetic.offset) << n) | input;
        let range = u64::from(self.arithmetic.range);
        let value = numerator / range;
        self.arithmetic.offset = (numerator % range) as u16;
        self.arithmetic.last = input & 1 != 0;
        self.reader.record(field, SyntaxValue::UInt(value));
        Ok(value as u32)
    }

    pub fn bypass(&mut self, field: FieldSpec) -> Result<bool> {
        Ok(self.bins(field, 1)? != 0)
    }

    pub fn unary(&mut self, field: FieldSpec, max: usize) -> Result<usize> {
        let mut n = 0;
        while n < max && self.bypass(field)? {
            n += 1;
        }
        Ok(n)
    }

    pub fn exp_golomb(&mut self, field: FieldSpec, order: u32) -> Result<u32> {
        let mut n = order;
        while self.bypass(field)? {
            n += 1;
            if n > 24 {
                return Err(DecodeError::Invalid("CABAC Exp-Golomb prefix"));
            }
        }
        Ok((1 << n) - (1 << order) + self.bins(field, n)?)
    }

    pub fn align_bypass(&mut self) -> Result<()> {
        if self.arithmetic.offset >= 256 {
            return Err(DecodeError::Invalid("aligned bypass offset"));
        }
        self.arithmetic.range = 256;
        Ok(())
    }

    pub fn pcm_flag(&mut self) -> Result<bool> {
        // A PCM block is followed by pcm_alignment_zero_bit, not an RBSP
        // or subset stop bit. Both terminal interval values occur in input.
        self.terminal(Syntax::F.pcm_flag, false)
    }

    pub fn terminate(&mut self, field: FieldSpec) -> Result<bool> {
        self.terminal(field, true)
    }

    fn terminal(&mut self, field: FieldSpec, stop: bool) -> Result<bool> {
        let a = &mut self.arithmetic;
        a.range -= 2;
        let terminated = a.offset >= a.range;
        if terminated {
            // §9.3.4.3.5 shares the final preload/refill bit with the stop bit.
            if stop && !a.last {
                self.reader.record(field, SyntaxValue::Bool(true));
                self.reader.invalid("CABAC stop bit");
                return Err(DecodeError::Invalid("CABAC stop bit"));
            }
        } else {
            a.renormalize(self.reader, field)?;
        }
        self.reader.record(field, SyntaxValue::Bool(terminated));
        Ok(terminated)
    }

    pub fn zero_alignment(&mut self, field: FieldSpec) -> Result<()> {
        while !self.reader.bits.is_byte_aligned() {
            self.reader
                .zero(field, 1, "HEVC alignment bit must be zero")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::{ByteCursor, NodeStatus, StructSchema, WireInspect};

    struct Terminated;
    impl WireInspect for Terminated {
        type Error = DecodeError;
        const SCHEMA: &'static StructSchema = &Syntax::SCHEMA;
        fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self> {
            let f = Syntax::F;
            let (bytes, trace) = cursor.take_partition(f.substream, None, cursor.remaining())?;
            let mut input = Input::new(bytes, trace);
            let mut models = Models::new(SliceType::I, false, 0);
            let mut registers = Registers::default();
            let outcome = (|| {
                let mut c = Cabac::start(&mut input, &mut models, &mut registers)?;
                if !c.terminate(f.end_of_slice_segment_flag)? {
                    return Err(DecodeError::Invalid("expected CABAC termination"));
                }
                c.zero_alignment(f.rbsp_alignment_zero_bit)?;
                Ok(Self)
            })();
            cursor.finish_partition(input.trace);
            outcome
        }
    }

    #[test]
    fn bypass_tables_describe_the_bins_recorded_after_the_decision() {
        struct Suffixes;
        impl WireInspect for Suffixes {
            type Error = DecodeError;
            const SCHEMA: &'static StructSchema = &Syntax::SCHEMA;

            fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self> {
                let f = Syntax::F;
                let (bytes, trace) =
                    cursor.take_partition(f.substream, None, cursor.remaining())?;
                let mut input = Input::new(bytes, trace);
                let mut models = Models::new(SliceType::I, false, 0);
                let mut registers = Registers::default();
                let result =
                    Cabac::start(&mut input, &mut models, &mut registers).and_then(|mut c| {
                        c.bypass(f.sao_type_suffix)?;
                        c.bins(f.sao_eo_class_luma, 2)?;
                        c.bins(f.sao_eo_class_chroma, 2)?;
                        c.bypass(f.part_mode_suffix)?;
                        c.bins(f.intra_chroma_pred_mode_suffix, 2)?;
                        Ok(Self)
                    });
                cursor.finish_partition(input.trace);
                result
            }
        }

        // The initial nine bits plus eight refills encode 0xdd * 510.
        // The eight bypass bins in order are 1, 10, 11, 1 and 01.
        let data = [0xdc, 0x23, 0x00];
        let report = Suffixes::inspect_slice(&data);
        report.parsed.unwrap();
        for (path, code, label) in [
            ("sao_type_suffix", 1, "Edge offset"),
            ("sao_eo_class_luma", 2, "135 degrees"),
            ("sao_eo_class_chroma", 3, "45 degrees"),
            ("part_mode_suffix", 1, "3:1"),
            ("intra_chroma_pred_mode_suffix", 1, "Vertical"),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.value, SyntaxValue::UInt(code));
            assert_eq!(node.value_info().unwrap().label, label);
        }
        let short = Suffixes::inspect_slice(&data[..2]);
        assert!(short.parsed.is_err());
        let last = short
            .tree
            .find_by_path("intra_chroma_pred_mode_suffix")
            .unwrap();
        assert_eq!(last.status, NodeStatus::Truncated);
        assert!(last.value_info().is_none());
    }

    #[test]
    fn termination_consumes_the_rbsp_stop_bit_once() {
        // ivlOffset 509 lies in the terminal subinterval [508, 510).
        let report = Terminated::inspect_slice(&[0xfe, 0x80]);
        report.parsed.unwrap();
        let initial = report.tree.find_by_path("ivl_offset").unwrap();
        assert_eq!(initial.value, SyntaxValue::UInt(509));
        assert_eq!(initial.span.effective_bits, 9);
        let end = report
            .tree
            .find_by_path("end_of_slice_segment_flag")
            .unwrap();
        assert_eq!(end.span.effective_bits, 0);
        assert_eq!(end.value, SyntaxValue::Bool(true));
        assert_eq!(report.tree.nodes[0].span.end, BitPos::from_byte(2));
    }

    #[test]
    fn initialization_never_accepts_padding_or_reads_past_a_substream() {
        for (input, expected) in [
            (&[0xfe][..], NodeStatus::Truncated),
            (&[0xff, 0xff], NodeStatus::Invalid),
        ] {
            let report = Terminated::inspect_slice(input);
            assert!(report.parsed.is_err());
            assert_eq!(
                report.tree.find_by_path("ivl_offset").unwrap().status,
                expected
            );
        }
    }
}
