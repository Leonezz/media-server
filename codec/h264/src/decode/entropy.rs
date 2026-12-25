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

use super::{DecodeError::Invalid, Precision, Result};
use crate::slice::SliceType;

#[derive(WireSchema)]
#[wire(name = "coded_slice")]
#[wire_scope(nal_header)]
#[wire_scope(slice_header)]
#[wire_scope(slice_data)]
#[wire_transient(cabac_alignment_one_bit)]
#[wire_transient(cod_i_offset)]
#[wire_transient(renormalization_bits)]
#[wire_transient(bypass_bit)]
#[wire_computed(ctx_idx)]
#[wire_computed(bin_val)]
#[wire_computed(bypass_val)]
#[wire_computed(termination)]
#[wire_computed(initial_offset)]
#[wire_transient(cabac_bin)]
#[wire_transient(cabac_bypass)]
#[wire_transient(cabac_terminate)]
#[wire_scope(macroblock)]
#[wire_computed(mb_addr)]
#[wire_computed(mb_origin_x)]
#[wire_computed(mb_origin_y)]
#[wire_computed(skipped)]
#[wire_computed(qp_y)]
#[wire_transient(mb_skip_run)]
#[wire_scope(mb_skip_flag)]
#[wire_scope(mb_field_decoding_flag)]
#[wire_scope(mb_type)]
#[wire_scope(sub_mb_type)]
#[wire_scope(transform_size_8x8_flag)]
#[wire_scope(intra_mode)]
#[wire_scope(prev_intra_pred_mode_flag)]
#[wire_scope(rem_intra_pred_mode)]
#[wire_scope(intra_chroma_pred_mode)]
#[wire_scope(ref_idx_l0)]
#[wire_scope(ref_idx_l1)]
#[wire_scope(mvd_l0)]
#[wire_scope(mvd_l1)]
#[wire_scope(component)]
#[wire_scope(coded_block_pattern)]
#[wire_scope(mb_qp_delta)]
#[wire_scope(residual)]
#[wire_scope(residual_block)]
#[wire_scope(coded_block_flag)]
#[wire_scope(significant_coeff_flag)]
#[wire_scope(last_significant_coeff_flag)]
#[wire_scope(coeff_abs_level_minus1)]
#[wire_scope(coeff_sign_flag)]
#[wire_scope(coeff_token)]
#[wire_transient(trailing_ones_sign_flag)]
#[wire_scope(level)]
#[wire_transient(level_prefix)]
#[wire_transient(level_suffix)]
#[wire_scope(total_zeros)]
#[wire_scope(run_before)]
#[wire_computed(total_coeff)]
#[wire_computed(trailing_ones)]
#[wire_transient(code_num)]
#[wire_transient(code_bit)]
#[wire_computed(value)]
#[wire_transient(pcm_alignment_zero_bit)]
#[wire_scope(pcm_plane)]
#[wire_transient(pcm_sample)]
#[wire_scope(end_of_slice_flag)]
#[wire_transient(rbsp_stop_one_bit)]
#[wire_transient(rbsp_alignment_zero_bit)]
#[wire_transient(cabac_zero_word)]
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

/// Frame-coded block categories including common-mode 4:4:4.
/// Discriminants are ctxBlockCat in tables 9-34 and 9-40.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Category {
    LumaDc,
    LumaAc,
    Luma4,
    ChromaDc,
    ChromaAc,
    Luma8,
    CbDc,
    CbAc,
    Cb4,
    Cb8,
    CrDc,
    CrAc,
    Cr4,
    Cr8,
}

/// Spatial context is derived at the point where the transform block is visited.
/// CABAC uses the two coded-block flags. CAVLC uses the average coefficient count.
pub(super) struct Neighbours {
    pub left: Option<u8>,
    pub top: Option<u8>,
    pub intra: bool,
    pub field: bool,
}

#[derive(Default)]
pub(super) struct Entropy {
    arithmetic: Option<cabac::Engine>,
    previous_delta: bool,
    precision: Precision,
}

impl Entropy {
    pub fn cavlc(precision: Precision) -> Self {
        Self {
            precision,
            ..Self::default()
        }
    }

    pub fn cabac(
        c: &mut impl BitCursor,
        qp: u8,
        init: Option<u8>,
        precision: Precision,
        common_444: bool,
    ) -> Result<Self> {
        while !c.is_byte_aligned() {
            if !c.bit(Syntax::F.cabac_alignment_one_bit)? {
                return Err(c.field_error(
                    Syntax::F.cabac_alignment_one_bit,
                    Invalid("cabac_alignment_one_bit"),
                ));
            }
        }
        Ok(Self {
            arithmetic: Some(cabac::Engine::start(c, qp, init, common_444)?),
            precision,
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

    pub fn field_flag(&mut self, c: &mut impl BitCursor, inc: usize) -> Result<bool> {
        c.scope(Syntax::F.mb_field_decoding_flag, |c| {
            match &mut self.arithmetic {
                Some(a) => a.flag(c, 70 + inc),
                None => Ok(c.bit(Syntax::F.code_bit)?),
            }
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

    /// Return the original code and its Intra macroblock type, if present.
    pub fn mb_type(
        &mut self,
        c: &mut impl BitCursor,
        kind: SliceType,
        inc: usize,
        chroma_pattern: bool,
    ) -> Result<(u8, Option<u8>)> {
        c.scope(Syntax::F.mb_type, |c| {
            let offset = match kind {
                SliceType::I => 0,
                SliceType::P => 5,
                SliceType::B => 23,
                _ => return Err(Invalid("slice type")),
            };
            let code = match &mut self.arithmetic {
                Some(a) => a.mb_type(c, kind, inc)?,
                None => limited_ue(c, offset + 25, "mb_type")?,
            };
            value(c, code);
            let intra = code.checked_sub(offset);
            // §7.4.5: CodedBlockPatternChroma must be zero in 4:0:0
            // and common 4:4:4, including implicit I_16x16 patterns.
            if !chroma_pattern && matches!(intra, Some(5..=12 | 17..=24)) {
                return Err(Invalid("I16 chroma pattern"));
            }
            Ok((code, intra))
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
            let half = 26 + self.precision.qp_offset() / 2;
            let delta = match &mut self.arithmetic {
                Some(a) => {
                    let code = a.unary(
                        c,
                        [60 + usize::from(self.previous_delta), 62, 63],
                        (2 * half + 1) as u8,
                    )? as i8;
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
            if !(-half..half).contains(&delta) {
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
                Some(a) => a.residual(c, cat, neighbours, levels, self.precision),
                None => cavlc::residual(c, cat, neighbours, levels, self.precision),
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
            field: false,
        };
        assert_eq!(
            Entropy::default().residual(c, 4, Category::Luma4, n, &mut levels)?,
            1
        );
        Ok(levels)
    }

    #[test]
    fn mb_delta_limits_follow_qp_bd_offset_in_plain_and_traced_reads() {
        // se(v) codes for -33, -32, 31 and 32.
        for (bytes, expected) in [
            ([0x02, 0x18], None),
            ([0x02, 0x08], Some(-32)),
            ([0x07, 0xc0], Some(31)),
            ([0x02, 0x00], None),
        ] {
            let make = || Entropy::cavlc(Precision { extra_bits: 2 });
            let mut plain = OwnedRbspBitReader::new(&bytes);
            let result = make().delta(&mut plain);
            let report = inspect_rbsp(Syntax::SCHEMA.root, &bytes, |c| make().delta(c));
            match expected {
                Some(delta) => {
                    assert_eq!(result.unwrap(), delta);
                    assert_eq!(report.parsed.unwrap(), delta);
                    let code = report.tree.find_by_path("mb_qp_delta.code_num").unwrap();
                    assert_eq!(code.value, SyntaxValue::Int(i64::from(delta)));
                    assert_eq!(code.span.effective_bits, plain.logical_bits_read());
                }
                None => {
                    assert!(matches!(result, Err(Invalid("mb_qp_delta"))));
                    assert!(matches!(report.parsed, Err(Invalid("mb_qp_delta"))));
                }
            }
            let mut low = OwnedRbspBitReader::new(&bytes);
            assert!(matches!(
                Entropy::default().delta(&mut low),
                Err(Invalid("mb_qp_delta"))
            ));
        }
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
    fn common_pattern_rejects_an_implicit_i16_chroma_group_at_mb_type() {
        // I_16x16_0_1_0 is mb_type 5 in an I slice. ue(5) = 00110.
        let bytes = [0b0011_0111];
        let mut plain = OwnedRbspBitReader::new(&bytes);
        assert!(matches!(
            Entropy::default().mb_type(&mut plain, SliceType::I, 0, false),
            Err(Invalid("I16 chroma pattern"))
        ));
        let report = inspect_rbsp(Syntax::SCHEMA.root, &bytes, |c| {
            Entropy::default().mb_type(c, SliceType::I, 0, false)
        });
        assert!(matches!(report.parsed, Err(Invalid("I16 chroma pattern"))));
        let node = report.tree.find_by_path("mb_type").unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.span.effective_bits, 5);
        assert_eq!(plain.logical_bits_read(), 5);
        let mut valid = OwnedRbspBitReader::new(&bytes);
        assert_eq!(
            Entropy::default()
                .mb_type(&mut valid, SliceType::I, 0, true)
                .unwrap(),
            (5, Some(5))
        );
    }

    #[test]
    fn chroma_dc_422_uses_its_own_token_and_total_zeros_tables() {
        fn read(c: &mut impl BitCursor) -> Result<[i32; 8]> {
            let mut levels = [0; 8];
            let n = Neighbours {
                left: None,
                top: None,
                intra: true,
                field: false,
            };
            assert_eq!(
                Entropy::default().residual(c, 17, Category::ChromaDc, n, &mut levels)?,
                1
            );
            Ok(levels)
        }
        // nC = -2. Token 01, negative sign, total_zeros = 7 (00000).
        let bytes = [0b0110_0000, 0xa5];
        let mut plain = OwnedRbspBitReader::new(&bytes);
        let levels = read(&mut plain).unwrap();
        assert_eq!(levels, [0, 0, 0, 0, 0, 0, 0, -1]);
        assert_eq!(plain.logical_bits_read(), 8);
        assert_eq!(plain.read_bits(8).unwrap(), 0xa5);
        let report = inspect_rbsp(Syntax::SCHEMA.root, &bytes, |c| read(c));
        assert_eq!(report.parsed.unwrap(), levels);
        for (field, start, len) in [
            ("coeff_token", 0, 2),
            ("trailing_ones_sign_flag", 2, 1),
            ("total_zeros", 3, 5),
        ] {
            let node = report
                .tree
                .find_by_path(&format!("residual_block[17].{field}"))
                .unwrap();
            assert_eq!(node.span.start.to_wire_bits(), start);
            assert_eq!(node.span.effective_bits, len);
        }
        // Start the symbol a bit late to cut the final zero run short.
        let short = [0b0011_0000];
        let mut plain = OwnedRbspBitReader::new(&short);
        plain.read_bits(1).unwrap();
        assert!(matches!(
            read(&mut plain),
            Err(super::super::DecodeError::Wire(_))
        ));
        let report = inspect_rbsp(Syntax::SCHEMA.root, &short, |c| {
            c.bit(Syntax::F.code_bit)?;
            read(c)
        });
        assert!(matches!(
            report.parsed,
            Err(super::super::DecodeError::Wire(_))
        ));
        let node = report
            .tree
            .find_by_path("residual_block[17].total_zeros")
            .unwrap();
        assert_eq!(node.status, NodeStatus::Truncated);
    }

    #[test]
    fn arithmetic_start_and_terminal_share_the_ninth_bit() {
        let mut c = OwnedRbspBitReader::new(&[0xfe, 0x80]);
        let mut reader = Entropy::cabac(&mut c, 26, None, Precision::default(), false).unwrap();
        assert!(reader.end_flag(&mut c).unwrap());
        assert_eq!(c.logical_bits_read(), 9);
        assert_eq!(c.read_bits(7).unwrap(), 0);
        let report = inspect_rbsp(Syntax::SCHEMA.root, &[0xff, 0], |c| {
            Entropy::cabac(c, 26, None, Precision::default(), false)
        });
        assert!(matches!(report.parsed, Err(Invalid("codIOffset"))));
        assert_eq!(
            report.tree.find_by_path("cod_i_offset").unwrap().status,
            NodeStatus::Invalid
        );
        let report = inspect_rbsp(Syntax::SCHEMA.root, &[0xff], |c| {
            Entropy::cabac(c, 26, None, Precision::default(), false)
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
