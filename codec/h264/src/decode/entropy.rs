//! H.264 §7.3.5 syntax shared by the ordinary and inspecting bit cursors.
//!
//! Arithmetic codes overlap syntax-element boundaries. Each group covers the
//! actual refill / bypass bits consumed there. Decoded symbols and the context
//! numbers that produced them are separate zero-length nodes.

mod cabac;
mod cavlc;
mod contexts;
mod vlc;

use wire_codec::{BitCursor, SyntaxValue, WireSchema};

use super::{DecodeError::Invalid, Result};
use crate::slice::SliceType;

#[derive(WireSchema)]
#[wire(spec = media_standards::H264_2026, syntax = "7.3.5", semantics = "7.4.5")]
#[wire(name = "coded_slice")]
#[wire_scope(
    nal_header,
    doc = "Syntax group containing the one-byte NAL unit header fields preceding the slice header."
)]
#[wire_scope(
    slice_header,
    doc = "Syntax group containing the slice header elements preceding slice_data."
)]
#[wire_scope(
    slice_data,
    doc = "Syntax group covering the entropy-coded macroblock sequence of the slice prior to RBSP trailing bits."
)]
#[wire_transient(
    cabac_alignment_one_bit,
    doc = "Byte-alignment padding bit (fixed to 1) inserted after the slice header before CABAC initialization."
)]
#[wire_transient(
    cod_i_offset,
    doc = "Nine-bit initial CABAC arithmetic offset (0 to 509) loaded at slice start or after an I_PCM macroblock."
)]
#[wire_transient(
    renormalization_bits,
    doc = "Bitstream refill bits shifted into the CABAC offset register during interval renormalization."
)]
#[wire_transient(
    bypass_bit,
    doc = "Single bitstream bit shifted into the CABAC offset register for an equiprobable bypass bin."
)]
#[wire_computed(
    ctx_idx,
    semantics = "9.3.3.1",
    doc = "CABAC probability context selected for this bin from the syntax element and decoding state."
)]
#[wire_computed(
    bin_val,
    semantics = "9.3.3.2",
    doc = "Bin decoded by comparing the arithmetic offset with the context-dependent subinterval boundary."
)]
#[wire_computed(
    bypass_val,
    semantics = "9.3.3.2.3",
    doc = "Bypass bin obtained by shifting in one bit and comparing the new offset with the arithmetic range."
)]
#[wire_computed(
    termination,
    semantics = "9.3.3.2.4",
    doc = "True when the arithmetic offset falls within the final two units of the interval."
)]
#[wire_computed(
    initial_offset,
    semantics = "9.3.1.2",
    doc = "CABAC arithmetic offset initialized from nine lookahead bits at startup or after an I_PCM block."
)]
#[wire_transient(
    cabac_bin,
    doc = "Context-coded CABAC bin symbol spanning the normalized arithmetic bits attributed to that bin."
)]
#[wire_transient(
    cabac_bypass,
    doc = "Equiprobable bypass-coded CABAC bin symbol spanning the arithmetic bit attributed to that bin."
)]
#[wire_transient(
    cabac_terminate,
    doc = "CABAC termination bin symbol decoded against the final two units of the arithmetic interval (used for I_PCM and end_of_slice_flag)."
)]
#[wire_scope(
    macroblock,
    doc = "Syntax group for one macroblock layer, indexed by raster-scan macroblock address in the picture."
)]
#[wire_computed(
    mb_addr,
    doc = "Current macroblock address as the decoder advances from the first macroblock of the slice."
)]
#[wire_computed(
    mb_origin_x,
    unit = "px",
    doc = "Horizontal luma origin, 16 times the remainder of dividing the macroblock address by the row width in macroblocks."
)]
#[wire_computed(
    mb_origin_y,
    unit = "px",
    doc = "Vertical luma origin, 16 times the integer quotient of the macroblock address and row width in macroblocks."
)]
#[wire_computed(
    skipped,
    doc = "True for a macroblock covered by a skip run or marked skipped by a CABAC skip flag."
)]
#[wire_computed(
    qp_y,
    doc = "Luma quantizer after applying the macroblock delta, if present, to the previous quantizer modulo 52."
)]
#[wire_transient(
    mb_skip_run,
    doc = "CAVLC Exp-Golomb codeword giving the number of consecutive skipped macroblocks in P or B slices."
)]
#[wire_scope(
    mb_skip_flag,
    doc = "Syntax group for the CABAC flag indicating whether the current P or B macroblock is skipped."
)]
#[wire_scope(
    mb_type,
    doc = "Syntax group for the macroblock type codeword selecting prediction mode, partitioning, and I_PCM or Intra_16x16 parameters."
)]
#[wire_scope(
    sub_mb_type,
    doc = "Syntax group for a sub-macroblock type codeword, indexed by 8x8 sub-macroblock (0 to 3), selecting sub-partition shape and list usage."
)]
#[wire_scope(
    transform_size_8x8_flag,
    doc = "Syntax group for the flag selecting 8x8 (true) versus 4x4 (false) luma transform and Intra_NxN block size."
)]
#[wire_scope(
    intra_mode,
    doc = "Syntax group for one Intra_4x4 or Intra_8x8 luma prediction mode, indexed by block coding order (0 to 15 or 0 to 3)."
)]
#[wire_scope(
    prev_intra_pred_mode_flag,
    doc = "Syntax group for the flag indicating whether the luma intra block uses the predicted mode (true) or codes rem_intra_pred_mode (false)."
)]
#[wire_scope(
    rem_intra_pred_mode,
    doc = "Syntax group for the 3-bit remaining intra prediction mode codeword (0 to 7) coded when prev_intra_pred_mode_flag is false."
)]
#[wire_scope(
    intra_chroma_pred_mode,
    doc = "Syntax group for the intra chroma prediction mode codeword (0 DC, 1 horizontal, 2 vertical, 3 plane)."
)]
#[wire_scope(
    ref_idx_l0,
    doc = "Syntax group for the reference picture list 0 index codeword, indexed by macroblock partition."
)]
#[wire_scope(
    ref_idx_l1,
    doc = "Syntax group for the reference picture list 1 index codeword in B slices, indexed by macroblock partition."
)]
#[wire_scope(
    mvd_l0,
    doc = "Syntax group for a list 0 motion vector difference pair, indexed by partition or sub-partition slot."
)]
#[wire_scope(
    mvd_l1,
    doc = "Syntax group for a list 1 motion vector difference pair in B slices, indexed by partition or sub-partition slot."
)]
#[wire_scope(
    component,
    doc = "Syntax group for one signed motion vector difference component in quarter-luma-sample units, indexed by axis (0 horizontal, 1 vertical)."
)]
#[wire_scope(
    coded_block_pattern,
    doc = "Coded block pattern with a four-bit luma mask and a two-bit chroma code for no coefficients (0), DC only (1) or DC and AC (2)."
)]
#[wire_scope(
    mb_qp_delta,
    doc = "Syntax group for the signed macroblock QP delta codeword (-26 to 25) applied modulo 52 to the previous luma quantizer."
)]
#[wire_scope(
    residual,
    doc = "Syntax group containing all coded luma and chroma transform residual blocks for the macroblock."
)]
#[wire_scope(
    residual_block,
    doc = "Syntax group for one transform block residual, indexed by block slot (0 luma DC, 1 to 16 luma blocks, 17 to 18 chroma DC, 19 to 26 chroma AC)."
)]
#[wire_scope(
    coded_block_flag,
    doc = "Syntax group for the CABAC flag indicating whether this transform block contains at least one nonzero coefficient."
)]
#[wire_scope(
    significant_coeff_flag,
    doc = "Syntax group for the CABAC flag indicating whether the coefficient at this scan position is nonzero, indexed by scan position."
)]
#[wire_scope(
    last_significant_coeff_flag,
    doc = "Syntax group for the CABAC flag indicating whether this nonzero coefficient is the last in scan order, indexed by scan position."
)]
#[wire_scope(
    coeff_abs_level_minus1,
    doc = "Syntax group for the CABAC coefficient magnitude minus 1 codeword, indexed by scan position and coded in reverse scan order."
)]
#[wire_scope(
    coeff_sign_flag,
    doc = "Syntax group for the CABAC bypass sign flag (true for negative, false for positive), indexed by scan position."
)]
#[wire_scope(
    coeff_token,
    doc = "Syntax group for the CAVLC codeword jointly encoding TotalCoeff and TrailingOnes for this transform block."
)]
#[wire_transient(
    trailing_ones_sign_flag,
    doc = "Single CAVLC sign bit for a trailing unit-magnitude coefficient in reverse scan order (true for -1, false for +1)."
)]
#[wire_scope(
    level,
    doc = "Syntax group for one CAVLC nonzero coefficient level after trailing ones, indexed by reverse-scan coefficient ordinal."
)]
#[wire_transient(
    level_prefix,
    doc = "Bit of a CAVLC coefficient level prefix. The number of zeros before the terminating one gives the prefix value."
)]
#[wire_transient(
    level_suffix,
    doc = "Fixed-width unsigned suffix bits completing a CAVLC coefficient level codeword when required by suffix length or escape prefix."
)]
#[wire_scope(
    total_zeros,
    doc = "Syntax group for the CAVLC codeword giving the total number of zero coefficients before the last nonzero coefficient."
)]
#[wire_scope(
    run_before,
    doc = "Syntax group for the CAVLC codeword giving the run of consecutive zeros before a nonzero coefficient, indexed by reverse-scan coefficient ordinal."
)]
#[wire_computed(
    total_coeff,
    semantics = "9.2.1",
    doc = "Number of nonzero transform coefficients decoded from the CAVLC coefficient token."
)]
#[wire_computed(
    trailing_ones,
    semantics = "9.2.1",
    doc = "Count of trailing coefficients of magnitude one from the CAVLC coefficient token, capped at three."
)]
#[wire_transient(
    code_num,
    doc = "Raw CAVLC numeric codeword (Exp-Golomb, truncated Exp-Golomb, or fixed-width bits) decoded by the enclosing syntax element."
)]
#[wire_transient(
    code_bit,
    doc = "Single raw CAVLC flag bit or variable-length codeword bit read within the enclosing syntax element."
)]
#[wire_computed(
    value,
    semantics = "9",
    doc = "Integer reconstructed by decoding the bins or codeword of the enclosing syntax element."
)]
#[wire_transient(
    pcm_alignment_zero_bit,
    doc = "Byte-alignment padding bit (fixed to 0) preceding raw I_PCM sample bytes."
)]
#[wire_scope(
    pcm_plane,
    doc = "Syntax group of raw I_PCM samples for one colour plane, indexed by component (0 for Y, 1 for Cb, 2 for Cr)."
)]
#[wire_transient(
    pcm_sample,
    doc = "Uncompressed 8-bit luma or chroma sample in raster order within an I_PCM macroblock."
)]
#[wire_scope(
    end_of_slice_flag,
    doc = "Syntax group for the CABAC termination flag indicating whether this macroblock ends the slice."
)]
#[wire_transient(
    rbsp_stop_one_bit,
    doc = "Fixed 1-bit RBSP trailing stop marker terminating CAVLC slice data before zero-bit alignment."
)]
#[wire_transient(
    rbsp_alignment_zero_bit,
    doc = "Byte-alignment trailing padding bit (expected 0) completing the final byte of the slice RBSP."
)]
#[wire_transient(
    cabac_zero_word,
    doc = "Sixteen-bit zero padding word (fixed to 0x0000) optionally appended after CABAC slice RBSP alignment."
)]
pub(super) struct Syntax;

fn value(c: &mut impl BitCursor, number: impl Into<i64>) {
    c.computed(Syntax::F.value, || (SyntaxValue::Int(number.into()), None));
}

fn limited_ue(c: &mut impl BitCursor, max: u8, name: &'static str) -> Result<u8> {
    c.try_map_ue(Syntax::F.code_num, |v| {
        if v <= u64::from(max) {
            Ok(v as u8)
        } else {
            Err(Invalid(name))
        }
    })
}

/// Only the dependent block categories of frame-coded 4:2:0 and monochrome.
/// Discriminants are ctxBlockCat in tables 9-34 and 9-40.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Category {
    LumaDc,
    LumaAc,
    Luma4,
    ChromaDc,
    ChromaAc,
    Luma8,
}

/// Spatial context is derived at the point where the transform block is visited.
/// CABAC uses the two coded-block flags. CAVLC uses the average coefficient count.
pub(super) struct Neighbours {
    pub left: Option<u8>,
    pub top: Option<u8>,
    pub intra: bool,
}

#[derive(Default)]
pub(super) struct Entropy {
    arithmetic: Option<cabac::Engine>,
    previous_delta: bool,
}

impl Entropy {
    pub fn cabac(c: &mut impl BitCursor, qp: u8, init: Option<u8>) -> Result<Self> {
        while !c.is_byte_aligned() {
            if !c.bit(Syntax::F.cabac_alignment_one_bit)? {
                return Err(c.field_error(
                    Syntax::F.cabac_alignment_one_bit,
                    Invalid("cabac_alignment_one_bit"),
                ));
            }
        }
        Ok(Self {
            arithmetic: Some(cabac::Engine::start(c, qp, init)?),
            previous_delta: false,
        })
    }

    pub fn restart_after_pcm(&mut self, c: &mut impl BitCursor) -> Result<()> {
        if let Some(engine) = &mut self.arithmetic {
            engine.restart(c)?;
        }
        Ok(())
    }

    pub fn skip_flag(&mut self, c: &mut impl BitCursor, b: bool, inc: usize) -> Result<bool> {
        let engine = self
            .arithmetic
            .as_mut()
            .ok_or(Invalid("mb_skip_flag in CAVLC"))?;
        c.scope(Syntax::F.mb_skip_flag, |c| {
            engine.flag(c, if b { 24 } else { 11 } + inc)
        })
    }

    pub fn end_flag(&mut self, c: &mut impl BitCursor) -> Result<bool> {
        let engine = self
            .arithmetic
            .as_mut()
            .ok_or(Invalid("end_of_slice_flag in CAVLC"))?;
        c.scope(Syntax::F.end_of_slice_flag, |c| {
            let end = engine.terminate(c)?;
            value(c, end);
            Ok(end)
        })
    }

    pub fn mb_type(&mut self, c: &mut impl BitCursor, kind: SliceType, inc: usize) -> Result<u8> {
        c.scope(Syntax::F.mb_type, |c| {
            let code = match &mut self.arithmetic {
                Some(a) => a.mb_type(c, kind, inc)?,
                None => limited_ue(
                    c,
                    match kind {
                        SliceType::I => 25,
                        SliceType::P => 30,
                        SliceType::B => 48,
                        _ => return Err(Invalid("slice type")),
                    },
                    "mb_type",
                )?,
            };
            value(c, code);
            Ok(code)
        })
    }

    pub fn sub_type(&mut self, c: &mut impl BitCursor, index: u32, b: bool) -> Result<u8> {
        c.scope_indexed(Syntax::F.sub_mb_type, index, |c| {
            let code = match &mut self.arithmetic {
                Some(a) => a.sub_type(c, b)?,
                None => limited_ue(c, if b { 12 } else { 3 }, "sub_mb_type")?,
            };
            value(c, code);
            Ok(code)
        })
    }

    pub fn transform_8x8(&mut self, c: &mut impl BitCursor, inc: usize) -> Result<bool> {
        c.scope(Syntax::F.transform_size_8x8_flag, |c| {
            match &mut self.arithmetic {
                Some(a) => a.flag(c, 399 + inc),
                None => Ok(c.bit(Syntax::F.code_bit)?),
            }
        })
    }

    pub fn intra_mode(&mut self, c: &mut impl BitCursor, index: u32) -> Result<Option<u8>> {
        let f = Syntax::F;
        c.scope_indexed(f.intra_mode, index, |c| {
            let previous = c.scope(f.prev_intra_pred_mode_flag, |c| {
                match &mut self.arithmetic {
                    Some(a) => a.flag(c, 68),
                    None => Ok(c.bit(f.code_bit)?),
                }
            })?;
            if previous {
                return Ok(None);
            }
            c.scope(f.rem_intra_pred_mode, |c| {
                let rem = match &mut self.arithmetic {
                    Some(a) => a.bin(c, 69)? | (a.bin(c, 69)? << 1) | (a.bin(c, 69)? << 2),
                    None => c.u8_bits(f.code_num, 3)?,
                };
                value(c, rem);
                Ok(Some(rem))
            })
        })
    }

    pub fn chroma_mode(&mut self, c: &mut impl BitCursor, inc: usize) -> Result<u8> {
        c.scope(Syntax::F.intra_chroma_pred_mode, |c| {
            let mode = match &mut self.arithmetic {
                Some(a) => a.unary(c, [64 + inc, 67, 67], 3)?,
                None => limited_ue(c, 3, "intra_chroma_pred_mode")?,
            };
            value(c, mode);
            Ok(mode)
        })
    }

    pub fn ref_idx(
        &mut self,
        c: &mut impl BitCursor,
        list: usize,
        index: u32,
        active: u8,
        inc: usize,
    ) -> Result<u8> {
        let f = Syntax::F;
        c.scope_indexed([f.ref_idx_l0, f.ref_idx_l1][list], index, |c| {
            let idx = match &mut self.arithmetic {
                Some(a) => a.unary(c, [54 + inc, 58, 59], active)?,
                None => u8::try_from(c.te(f.code_num, u64::from(active - 1))?)
                    .map_err(|_| Invalid("ref_idx"))?,
            };
            if idx >= active {
                return Err(Invalid("ref_idx outside active list"));
            }
            value(c, idx);
            Ok(idx)
        })
    }

    pub fn mvd(
        &mut self,
        c: &mut impl BitCursor,
        list: usize,
        index: u32,
        sums: [u32; 2],
    ) -> Result<[i16; 2]> {
        let f = Syntax::F;
        c.scope_indexed([f.mvd_l0, f.mvd_l1][list], index, |c| {
            let mut vector = [0; 2];
            for (axis, x) in vector.iter_mut().enumerate() {
                *x = c.scope_indexed(f.component, axis as u32, |c| {
                    let d = match &mut self.arithmetic {
                        Some(a) => a.mvd(c, axis, sums[axis])?,
                        None => c.try_map_se(f.code_num, |v| {
                            i16::try_from(v).map_err(|_| Invalid("mvd"))
                        })?,
                    };
                    value(c, d);
                    Ok::<_, super::DecodeError>(d)
                })?;
            }
            Ok(vector)
        })
    }

    pub fn pattern(
        &mut self,
        c: &mut impl BitCursor,
        intra: bool,
        chroma: bool,
        adjacent: [Option<u8>; 2],
    ) -> Result<u8> {
        c.scope(Syntax::F.coded_block_pattern, |c| {
            let pattern = match &mut self.arithmetic {
                Some(a) => a.pattern(c, chroma, adjacent)?,
                None => cavlc::pattern(c, intra, chroma)?,
            };
            value(c, pattern);
            Ok(pattern)
        })
    }

    pub fn no_delta(&mut self) {
        self.previous_delta = false;
    }

    pub fn delta(&mut self, c: &mut impl BitCursor) -> Result<i8> {
        c.scope(Syntax::F.mb_qp_delta, |c| {
            let delta = match &mut self.arithmetic {
                Some(a) => {
                    let code =
                        a.unary(c, [60 + usize::from(self.previous_delta), 62, 63], 53)? as i8;
                    if code & 1 != 0 {
                        (code + 1) / 2
                    } else {
                        -(code / 2)
                    }
                }
                None => c.try_map_se(Syntax::F.code_num, |v| {
                    i8::try_from(v).map_err(|_| Invalid("mb_qp_delta"))
                })?,
            };
            if !(-26..=25).contains(&delta) {
                return Err(Invalid("mb_qp_delta"));
            }
            self.previous_delta = delta != 0;
            value(c, delta);
            Ok(delta)
        })
    }

    pub fn residual(
        &mut self,
        c: &mut impl BitCursor,
        index: u32,
        cat: Category,
        neighbours: Neighbours,
        levels: &mut [i32],
    ) -> Result<u8> {
        c.scope_indexed(Syntax::F.residual_block, index, |c| {
            match &mut self.arithmetic {
                Some(a) => a.residual(c, cat, neighbours, levels),
                None => cavlc::residual(c, cat, neighbours, levels),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use wire_codec::{
        BitRead, NodeStatus,
        inspect::{OwnedRbspBitReader, TracedBitSource},
        inspect_rbsp,
    };

    use super::*;

    fn single(c: &mut impl BitCursor) -> Result<[i32; 16]> {
        let mut levels = [0; 16];
        let n = Neighbours {
            left: None,
            top: None,
            intra: true,
        };
        assert_eq!(
            Entropy::default().residual(c, 4, Category::Luma4, n, &mut levels)?,
            1
        );
        Ok(levels)
    }

    #[test]
    fn trailing_one_and_zero_run_have_distinct_wire_spans() {
        // Table 9-5: nC=0, token 01 -> (1,1). Negative sign, then
        // table 9-7 code 1 for no leading zeros. Ignore remaining bits.
        let bytes = [0b0111_0000];
        let mut plain = OwnedRbspBitReader::new(&bytes);
        let levels = single(&mut plain).unwrap();
        assert_eq!(levels[0], -1);
        assert_eq!(levels[1..], [0; 15]);
        assert_eq!(plain.logical_bits_read(), 4);
        let report = inspect_rbsp(Syntax::SCHEMA.root, &bytes, |c| single(c));
        assert_eq!(report.parsed.unwrap(), levels);
        for (field, start, len) in [
            ("coeff_token", 0, 2),
            ("trailing_ones_sign_flag", 2, 1),
            ("total_zeros", 3, 1),
        ] {
            let node = report
                .tree
                .find_by_path(&format!("residual_block[4].{field}"))
                .unwrap();
            assert_eq!(node.span.start.to_wire_bits(), start);
            assert_eq!(node.span.effective_bits, len);
        }
    }

    #[test]
    fn arithmetic_start_and_terminal_share_the_ninth_bit() {
        let mut c = OwnedRbspBitReader::new(&[0xfe, 0x80]);
        let mut reader = Entropy::cabac(&mut c, 26, None).unwrap();
        assert!(reader.end_flag(&mut c).unwrap());
        assert_eq!(c.logical_bits_read(), 9);
        assert_eq!(c.read_bits(7).unwrap(), 0);
        let report = inspect_rbsp(Syntax::SCHEMA.root, &[0xff, 0], |c| {
            Entropy::cabac(c, 26, None)
        });
        assert!(matches!(report.parsed, Err(Invalid("codIOffset"))));
        assert_eq!(
            report.tree.find_by_path("cod_i_offset").unwrap().status,
            NodeStatus::Invalid
        );
        let report = inspect_rbsp(Syntax::SCHEMA.root, &[0xff], |c| {
            Entropy::cabac(c, 26, None)
        });
        assert!(matches!(
            report.parsed,
            Err(super::super::DecodeError::Wire(_))
        ));
        assert_eq!(
            report.tree.find_by_path("cod_i_offset").unwrap().status,
            NodeStatus::Truncated
        );
    }
}
