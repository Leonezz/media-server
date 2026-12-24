//! H.265 §9.3. The arithmetic registers belong to one substream. Only the
//! probabilities, Rice state and palette predictor cross substream boundaries.
//!
//! An arithmetic bin may be decided without consuming any additional input.
//! The preload owns the first nine bits. Thereafter, each decoded bin or
//! bypass suffix owns exactly the physical bits consumed to refill its range.

use tokio_util::bytes::Bytes;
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
    ($($name:ident : $n:literal => $values:expr;)*) => {
        #[derive(WireSchema)]
        $(#[wire_transient($name)])*
        struct Decision;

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

#[derive(WireSchema)]
#[wire(name = "slice_segment_data")]
#[wire_transient(substream)]
#[wire_scope(coding_tree_unit)]
#[wire_scope(palette_coding)]
#[wire_scope(predictor)]
#[wire_scope(palette_component)]
#[wire_scope(palette_entry)]
#[wire_scope(palette_index)]
#[wire_scope(palette_run)]
#[wire_scope(palette_escape)]
#[wire_transient(palette_predictor_run)]
#[wire_transient(num_signalled_palette_entries)]
#[wire_transient(new_palette_entries)]
#[wire_transient(palette_escape_val_present_flag)]
#[wire_transient(num_palette_indices_minus1)]
#[wire_transient(palette_idx_idc)]
#[wire_transient(copy_above_indices_for_final_run_flag)]
#[wire_transient(palette_run_prefix)]
#[wire_transient(palette_run_suffix)]
#[wire_transient(palette_escape_val)]
#[wire_scope(coding_unit)]
#[wire_scope(prediction_unit)]
#[wire_scope(intra_chroma)]
#[wire_scope(chroma_block)]
#[wire_scope(chroma_cbf)]
#[wire_scope(cross_comp_pred)]
#[wire_scope(transform_unit)]
#[wire_scope(residual_coding)]
#[wire_scope(pcm_sample)]
#[wire_transient(ivl_offset)]
#[wire_transient(alignment_bit_equal_to_zero)]
#[wire_transient(pcm_alignment_zero_bit)]
#[wire_transient(rbsp_alignment_zero_bit)]
#[wire_transient(cabac_zero_word)]
#[wire_transient(pcm_sample_luma)]
#[wire_transient(pcm_sample_chroma)]
#[wire_transient(end_of_slice_segment_flag)]
#[wire_transient(end_of_subset_one_bit)]
#[wire_transient(pcm_flag)]
#[wire_transient(sao_merge_up_flag)]
#[wire_transient(sao_type_idx_chroma)]
#[wire_transient(sao_type_suffix)]
#[wire_transient(sao_offset_abs)]
#[wire_transient(sao_offset_sign)]
#[wire_transient(sao_band_position)]
#[wire_transient(sao_eo_class_luma)]
#[wire_transient(sao_eo_class_chroma)]
#[wire_transient(part_mode_suffix)]
#[wire_transient(mpm_idx)]
#[wire_transient(rem_intra_luma_pred_mode)]
#[wire_transient(intra_chroma_pred_mode_suffix)]
#[wire_transient(merge_idx_suffix)]
#[wire_transient(ref_idx_l1)]
#[wire_transient(ref_idx_suffix)]
#[wire_transient(mvp_l1_flag)]
#[wire_transient(abs_mvd_greater1_flag)]
#[wire_transient(abs_mvd_minus2)]
#[wire_transient(mvd_sign_flag)]
#[wire_transient(cbf_cr)]
#[wire_transient(cu_qp_delta_abs_suffix)]
#[wire_transient(cu_qp_delta_sign_flag)]
#[wire_transient(last_sig_coeff_x_suffix)]
#[wire_transient(last_sig_coeff_y_suffix)]
#[wire_transient(coeff_sign_flag)]
#[wire_transient(coeff_abs_level_remaining)]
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
