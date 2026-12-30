//! Base-layer HEVC reference picture sets (H.265 §§7.3.6.1, 7.3.7, 7.4.7 and 7.4.8).

use wire_codec::{BitCursor, FieldSpec, SyntaxValue, WireCodecError, WireCodecResult, WireSchema};

use crate::errors::HevcCodecResult;

// At most 16 decoded pictures including the current picture (Annex A).
const MAX_REFS: u32 = 15;
const MAX_DELTA_MINUS1: u32 = (1 << 15) - 1;

#[derive(WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "7.3.7", semantics = "7.4.8")]
#[wire_transient(
    num_short_term_ref_pic_sets,
    domain = Numeric,
    doc = "Number of short-term reference picture sets defined in the SPS (0..=64)."
)]
#[wire_scope(
    st_ref_pic_set,
    doc = "Short-term reference picture set indexed by set ID (0..num_short_term_ref_pic_sets in the SPS, or num_short_term_ref_pic_sets when inline in a slice)."
)]
#[wire_transient(
    inter_ref_pic_set_prediction_flag,
    domain = Flag,
    doc = "Present for set index > 0. True predicts this short-term RPS from a prior SPS set, false codes explicit negative and positive lists."
)]
#[wire_transient(
    delta_idx_minus1,
    domain = Numeric,
    doc = "Backward index offset minus 1 (0..idx) selecting which prior SPS short-term set to predict from when coded inline in a slice."
)]
#[wire_transient(
    delta_rps_sign,
    domain = Flag,
    doc = "Sign of deltaRps for inter-RPS prediction (false = positive, true = negative)."
)]
#[wire_transient(
    abs_delta_rps_minus1,
    domain = Numeric,
    doc = "Magnitude minus 1 (0..=32767, yielding 1..=32768) of deltaRps added to candidate POC deltas during inter-RPS prediction."
)]
#[wire_scope(
    predicted_pic,
    doc = "Inter-RPS prediction flags indexed by reference candidate (each picture in the predictor set, plus a trailing entry for deltaRps itself)."
)]
#[wire_transient(
    used_by_curr_pic_flag,
    domain = Flag,
    doc = "True if the shifted candidate picture is used by the current picture and retained (omitting use_delta_flag). Candidates shifted to POC delta 0 are excluded."
)]
#[wire_transient(
    use_delta_flag,
    domain = Flag,
    doc = "Present when used_by_curr_pic_flag is false. True retains the shifted candidate as an unused reference for future pictures, false discards it."
)]
#[wire_transient(
    num_negative_pics,
    domain = Numeric,
    doc = "Count of explicitly coded negative-delta short-term reference pictures (S0, 0..=15)."
)]
#[wire_transient(
    num_positive_pics,
    domain = Numeric,
    doc = "Count of explicitly coded positive-delta short-term reference pictures (S1, combined total with S0 at most 15)."
)]
#[wire_scope(
    negative_pic,
    doc = "Indexed negative-delta short-term reference entry (S0) in increasing distance order from the current picture."
)]
#[wire_transient(
    delta_poc_s0_minus1,
    domain = Numeric,
    doc = "Step magnitude minus 1 (0..=32767, yielding 1..=32768) cumulatively subtracted from the previous S0 delta POC (starting from 0)."
)]
#[wire_transient(
    used_by_curr_pic_s0_flag,
    domain = Flag,
    doc = "True if this negative-delta short-term picture is used by the current picture. False retains it only for following pictures."
)]
#[wire_scope(
    positive_pic,
    doc = "Indexed positive-delta short-term reference entry (S1) in increasing distance order from the current picture."
)]
#[wire_transient(
    delta_poc_s1_minus1,
    domain = Numeric,
    doc = "Step magnitude minus 1 (0..=32767, yielding 1..=32768) cumulatively added to the previous S1 delta POC (starting from 0)."
)]
#[wire_transient(
    used_by_curr_pic_s1_flag,
    domain = Flag,
    doc = "True if this positive-delta short-term picture is used by the current picture. False retains it only for following pictures."
)]
#[wire_transient(
    long_term_ref_pics_present_flag,
    domain = Flag,
    doc = "Enables long-term reference pictures in the sequence, gating SPS long-term candidates and slice long-term RPS syntax."
)]
#[wire_transient(
    num_long_term_ref_pics_sps,
    domain = Numeric,
    doc = "Number of candidate long-term reference pictures defined in the SPS (0..=32)."
)]
#[wire_scope(
    long_term_ref_pic_sps,
    doc = "Indexed SPS long-term reference candidate pairing a POC LSB with its default used-by-current-picture flag."
)]
#[wire_transient(
    lt_ref_pic_poc_lsb_sps,
    domain = Numeric,
    doc = "POC LSB of an SPS long-term reference candidate, coded in log2_max_pic_order_cnt_lsb_minus4 + 4 bits."
)]
#[wire_transient(
    used_by_curr_pic_lt_sps_flag,
    domain = Flag,
    doc = "True if this SPS long-term candidate is marked as used by a slice that selects it."
)]
#[wire_transient(
    short_term_ref_pic_set_sps_flag,
    domain = Flag,
    doc = "True selects a short-term RPS defined in the SPS. False signals an inline st_ref_pic_set in this slice header."
)]
#[wire_transient(
    short_term_ref_pic_set_idx,
    domain = Numeric,
    doc = "Zero-based index selecting an SPS short-term RPS, coded in ceil(log2(num_short_term_ref_pic_sets)) bits when more than one exists."
)]
#[wire_transient(
    num_long_term_sps,
    domain = Numeric,
    doc = "Number of slice long-term references selected from the SPS table (omitted and inferred 0 when the SPS table is empty)."
)]
#[wire_transient(
    num_long_term_pics,
    domain = Numeric,
    doc = "Number of slice long-term references signalled directly in the slice header (total short-term plus long-term entries at most 15)."
)]
#[wire_scope(
    long_term_ref_pic,
    doc = "Long-term reference indexed in slice order. The first num_long_term_sps entries select SPS candidates and the rest are signaled directly."
)]
#[wire_transient(
    lt_idx_sps,
    domain = Numeric,
    doc = "Zero-based index into the SPS long-term candidate table, coded in ceil(log2(num_long_term_ref_pics_sps)) bits when more than one exists."
)]
#[wire_transient(
    poc_lsb_lt,
    domain = Numeric,
    doc = "POC LSB of a directly signalled long-term reference picture, coded in log2_max_pic_order_cnt_lsb_minus4 + 4 bits."
)]
#[wire_transient(
    used_by_curr_pic_lt_flag,
    domain = Flag,
    doc = "True if this directly signalled long-term reference picture is used by the current picture."
)]
#[wire_transient(
    delta_poc_msb_present_flag,
    domain = Flag,
    doc = "True if delta_poc_msb_cycle_lt follows for full POC matching. False uses LSB-only matching and adds 0 to the group's cumulative cycle."
)]
#[wire_transient(
    delta_poc_msb_cycle_lt,
    domain = Numeric,
    doc = "Wire delta in POC MSB cycles accumulated independently within the SPS-indexed and direct long-term groups to form DeltaPocMsbCycleLt."
)]
#[wire_computed(
    num_pic_total_curr,
    domain = Numeric,
    doc = "Count of short-term and long-term reference pictures marked as used by the current picture."
)]
struct Rps;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShortTermPic {
    pub delta_poc: i32,
    pub used: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LongTermPic {
    pub poc_lsb: u16,
    /// Accumulated DeltaPocMsbCycleLt, or None for LSB-only matching.
    pub delta_msb_cycle: Option<u32>,
    pub used: bool,
}

/// Derived references in S0/S1 and long-term syntax order. Unused entries
/// still determine which pictures are retained for future decoding.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SliceRps {
    pub short_term: Vec<ShortTermPic>,
    pub long_term: Vec<LongTermPic>,
}

impl SliceRps {
    pub(crate) fn num_pic_total_curr(&self) -> u32 {
        (self.short_term.iter().filter(|p| p.used).count()
            + self.long_term.iter().filter(|p| p.used).count()) as u32
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ReferenceSets {
    poc_lsb_bits: u32,
    short_term: Vec<Vec<ShortTermPic>>,
    // None disables long-term syntax. Some([]) still permits inline entries.
    long_term: Option<Vec<(u16, bool)>>,
}

impl ReferenceSets {
    pub(super) fn decode_sps<C: BitCursor>(b: &mut C, poc_lsb_bits: u32) -> HevcCodecResult<Self> {
        if !(4..=16).contains(&poc_lsb_bits) {
            return Err(WireCodecError::InvalidData("invalid HEVC POC LSB width").into());
        }
        let f = Rps::F;
        let count = bounded_ue(b, f.num_short_term_ref_pic_sets, 64)?;
        let mut short_term = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let set = short_term_set(b, &short_term, false)?;
            short_term.push(set);
        }
        let long_term = if b.bit(f.long_term_ref_pics_present_flag)? {
            let count = bounded_ue(b, f.num_long_term_ref_pics_sps, 32)?;
            let mut entries = Vec::with_capacity(count as usize);
            for i in 0..count {
                entries.push(b.scope_indexed(f.long_term_ref_pic_sps, i, |b| {
                    let poc = b.u16_bits(f.lt_ref_pic_poc_lsb_sps, poc_lsb_bits)?;
                    let used = b.bit(f.used_by_curr_pic_lt_sps_flag)?;
                    Ok::<_, WireCodecError>((poc, used))
                })?);
            }
            Some(entries)
        } else {
            None
        };
        Ok(Self {
            poc_lsb_bits,
            short_term,
            long_term,
        })
    }

    /// Called immediately after slice_pic_order_cnt_lsb for non-IDR pictures.
    pub(super) fn decode_slice<C: BitCursor>(&self, b: &mut C) -> HevcCodecResult<SliceRps> {
        let f = Rps::F;
        let from_sps = b.try_map_bit(f.short_term_ref_pic_set_sps_flag, |flag| {
            if flag && self.short_term.is_empty() {
                return Err(WireCodecError::InvalidData(
                    "HEVC SPS has no short-term RPS",
                ));
            }
            Ok(flag)
        })?;
        let short_term = if from_sps {
            let idx = read_index(b, f.short_term_ref_pic_set_idx, self.short_term.len())?;
            self.short_term[idx].clone()
        } else {
            short_term_set(b, &self.short_term, true)?
        };
        let mut long_term = Vec::new();
        if let Some(candidates) = &self.long_term {
            let available = MAX_REFS - short_term.len() as u32;
            let from_sps = if candidates.is_empty() {
                0
            } else {
                bounded_ue(
                    b,
                    f.num_long_term_sps,
                    available.min(candidates.len() as u32),
                )?
            };
            let direct = bounded_ue(b, f.num_long_term_pics, available - from_sps)?;
            let mut cycle = 0;
            for i in 0..from_sps + direct {
                // SPS and explicit entries have independent cumulative deltas.
                // An absent cycle contributes zero but requires LSB-only lookup.
                if i == from_sps {
                    cycle = 0;
                }
                long_term.push(b.scope_indexed(f.long_term_ref_pic, i, |b| {
                    let (poc_lsb, used) = if i < from_sps {
                        let idx = read_index(b, f.lt_idx_sps, candidates.len())?;
                        candidates[idx]
                    } else {
                        (
                            b.u16_bits(f.poc_lsb_lt, self.poc_lsb_bits)?,
                            b.bit(f.used_by_curr_pic_lt_flag)?,
                        )
                    };
                    let delta_msb_cycle = if b.bit(f.delta_poc_msb_present_flag)? {
                        // At most 15 deltas, each no larger than 2^28.
                        cycle +=
                            bounded_ue(b, f.delta_poc_msb_cycle_lt, 1 << (32 - self.poc_lsb_bits))?;
                        Some(cycle)
                    } else {
                        None
                    };
                    Ok::<_, WireCodecError>(LongTermPic {
                        poc_lsb,
                        delta_msb_cycle,
                        used,
                    })
                })?);
            }
        }
        let rps = SliceRps {
            short_term,
            long_term,
        };
        b.computed(f.num_pic_total_curr, || {
            (SyntaxValue::UInt(rps.num_pic_total_curr().into()), None)
        });
        Ok(rps)
    }
}

fn bounded_ue<C: BitCursor>(b: &mut C, field: FieldSpec, max: u32) -> WireCodecResult<u32> {
    Ok(super::ue(b, field, u64::from(max))? as u32)
}

// A single SPS candidate implies index zero without consuming a bit.
fn read_index<C: BitCursor>(b: &mut C, field: FieldSpec, count: usize) -> WireCodecResult<usize> {
    if count == 0 {
        return Err(WireCodecError::InvalidData("no HEVC reference candidates"));
    }
    if count == 1 {
        return Ok(0);
    }
    let bits = usize::BITS - (count - 1).leading_zeros();
    b.try_map_bits(field, bits, |v| {
        if v >= count as u64 {
            return Err(WireCodecError::Malformed(format!(
                "HEVC {} {v} out of range for {count} candidates",
                field.descriptor().name
            )));
        }
        Ok(v as usize)
    })
}

fn short_term_set<C: BitCursor>(
    b: &mut C,
    previous: &[Vec<ShortTermPic>],
    in_slice: bool,
) -> WireCodecResult<Vec<ShortTermPic>> {
    let f = Rps::F;
    let idx = previous.len() as u32;
    b.scope_indexed(f.st_ref_pic_set, idx, |b| {
        if idx > 0 && b.bit(f.inter_ref_pic_set_prediction_flag)? {
            // In the SPS, prediction always uses the immediately preceding set.
            let offset = if in_slice {
                bounded_ue(b, f.delta_idx_minus1, idx - 1)?
            } else {
                0
            };
            return predicted_set(b, &previous[(idx - 1 - offset) as usize]);
        }
        let negative = bounded_ue(b, f.num_negative_pics, MAX_REFS)?;
        let positive = bounded_ue(b, f.num_positive_pics, MAX_REFS - negative)?;
        let mut entries = Vec::with_capacity((negative + positive) as usize);
        for (count, sign, scope, delta, used) in [
            (
                negative,
                -1,
                f.negative_pic,
                f.delta_poc_s0_minus1,
                f.used_by_curr_pic_s0_flag,
            ),
            (
                positive,
                1,
                f.positive_pic,
                f.delta_poc_s1_minus1,
                f.used_by_curr_pic_s1_flag,
            ),
        ] {
            let mut delta_poc = 0;
            for i in 0..count {
                entries.push(b.scope_indexed(scope, i, |b| {
                    let step = bounded_ue(b, delta, MAX_DELTA_MINUS1)? as i32 + 1;
                    delta_poc += sign * step;
                    Ok::<_, WireCodecError>(ShortTermPic {
                        delta_poc,
                        used: b.bit(used)?,
                    })
                })?);
            }
        }
        Ok(entries)
    })
}

fn predicted_set<C: BitCursor>(
    b: &mut C,
    reference: &[ShortTermPic],
) -> WireCodecResult<Vec<ShortTermPic>> {
    let f = Rps::F;
    let negative = b.bit(f.delta_rps_sign)?;
    let magnitude = bounded_ue(b, f.abs_delta_rps_minus1, MAX_DELTA_MINUS1)? as i32 + 1;
    let delta_rps = if negative { -magnitude } else { magnitude };
    let mut entries = Vec::with_capacity(reference.len() + 1);
    // The final flag pair describes deltaRps itself. A candidate shifted to
    // POC zero still owns flags in the bitstream but never enters the new set.
    let bases = reference.iter().map(|pic| pic.delta_poc).chain([0]);
    for (j, base) in bases.enumerate() {
        let delta_poc = base + delta_rps;
        b.scope_indexed(f.predicted_pic, j as u32, |b| {
            let validate = |keep| {
                if keep && delta_poc != 0 && entries.len() == MAX_REFS as usize {
                    return Err(WireCodecError::InvalidData(
                        "too many predicted HEVC references",
                    ));
                }
                Ok(keep)
            };
            let used = b.try_map_bit(f.used_by_curr_pic_flag, validate)?;
            let keep = used || b.try_map_bit(f.use_delta_flag, validate)?;
            if keep && delta_poc != 0 {
                entries.push(ShortTermPic { delta_poc, used });
            }
            Ok::<_, WireCodecError>(())
        })?;
    }
    // Equations 7-61/62 order S0 nearest negative first, then S1 nearest
    // positive first. The next prediction addresses this reordered sequence.
    entries.sort_unstable_by_key(|p| (p.delta_poc > 0, p.delta_poc.unsigned_abs()));
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use wire_codec::{
        BitPos, BitRead, BitWrite, MsbBitWriter, NodeStatus, RbspBitReader, SyntaxTree,
        inspect_rbsp,
    };

    use super::*;

    fn checked_slice(sets: &ReferenceSets, mut w: MsbBitWriter, expected: u32) -> SyntaxTree {
        let end = w.bits_written() as u32;
        w.write_bits(4, 0xa).unwrap(); // sentinel for the fields after the RPS
        let raw = w.into_ebsp_bytes();
        let mut plain = RbspBitReader::new(&raw);
        let decoded = sets.decode_slice(&mut plain).unwrap();
        assert_eq!(decoded.num_pic_total_curr(), expected);
        assert_eq!(plain.read_bits(4).unwrap(), 0xa);
        let report = inspect_rbsp(Rps::SCHEMA.root, &raw, |b| sets.decode_slice(b));
        assert_eq!(report.parsed.unwrap(), decoded);
        let tree = report.tree;
        assert!(tree.diagnostics.is_empty());
        assert_eq!(tree.root().unwrap().span.effective_bits, end);
        let total = tree.find_by_path("num_pic_total_curr").unwrap();
        assert_eq!(total.value, SyntaxValue::UInt(expected.into()));
        assert_eq!(total.span.effective_bits, 0);
        tree
    }

    #[test]
    fn chained_prediction_reorders_deltas_and_excludes_zero_before_the_next_set() {
        let mut w = MsbBitWriter::new();
        w.write_ue(3).unwrap();
        w.write_ue(2).unwrap();
        w.write_ue(1).unwrap();
        for (delta_minus1, used) in [(0, true), (1, false), (0, true)] {
            w.write_ue(delta_minus1).unwrap();
            w.write_bit(used);
        }
        // [-1, -3, +1] + 1 yields [-2, +1, +2], with +2 retained but unused.
        w.write_bits(3, 0b101).unwrap(); // predicted, positive, magnitude 1
        w.write_bits(5, 0b11011).unwrap(); // used, used, keep unused, used
        // Predict again from the ordered result, not the order of the flags.
        w.write_bits(3, 0b111).unwrap(); // predicted, negative, magnitude 1
        w.write_bits(6, 0b001011).unwrap(); // discard, used (zero), keep unused, used
        w.write_bit(false); // no long-term syntax
        let raw = w.into_ebsp_bytes();
        let sps = inspect_rbsp(Rps::SCHEMA.root, &raw, |b| ReferenceSets::decode_sps(b, 8));
        let sets = sps.parsed.unwrap();
        assert_eq!(
            sets,
            ReferenceSets::decode_sps(&mut RbspBitReader::new(&raw), 8).unwrap()
        );
        assert!(sps.tree.find_by_path("delta_idx_minus1").is_none());
        assert!(
            sps.tree
                .find_by_path("st_ref_pic_set[1].predicted_pic[2].use_delta_flag")
                .is_some()
        );
        assert!(
            sets.short_term[2]
                .iter()
                .map(|p| (p.delta_poc, p.used))
                .eq([(-1, true), (1, false)])
        );

        let mut selected = MsbBitWriter::new();
        selected.write_bits(3, 0b110).unwrap(); // select SPS set 2
        let tree = checked_slice(&sets, selected, 1);
        let idx = tree.find_by_path("short_term_ref_pic_set_idx").unwrap();
        assert_eq!(idx.span.start, BitPos::new(0, 1));
        assert_eq!(idx.span.effective_bits, 2);
        let mut inline = MsbBitWriter::new();
        inline.write_bits(2, 0b01).unwrap(); // inline, predicted
        inline.write_ue(1).unwrap(); // select set 1, skipping the last SPS set
        inline.write_bits(2, 0b11).unwrap(); // -1
        inline.write_bits(6, 0b001011).unwrap();
        let tree = checked_slice(&sets, inline, 1);
        assert_eq!(
            tree.find_by_path("st_ref_pic_set[3].delta_idx_minus1")
                .unwrap()
                .span
                .effective_bits,
            3
        );
    }

    #[test]
    fn indexed_and_direct_long_term_entries_preserve_escaped_offsets_and_usage() {
        let mut w = MsbBitWriter::new();
        w.write_ue(1).unwrap();
        w.write_bits(3, 0b111).unwrap(); // one empty short-term set, long-term enabled
        w.write_ue(3).unwrap();
        for (poc, used) in [(0, false), (1, false), (42, true)] {
            w.write_bits(16, poc).unwrap();
            w.write_bit(used);
        }
        let raw = w.into_ebsp_bytes();
        let report = inspect_rbsp(Rps::SCHEMA.root, &raw, |b| ReferenceSets::decode_sps(b, 16));
        let sets = report.parsed.unwrap();
        let poc = report
            .tree
            .find_by_path("long_term_ref_pic_sps[1].lt_ref_pic_poc_lsb_sps")
            .unwrap();
        assert_eq!(poc.span.start, BitPos::new(3, 4));
        assert_eq!(poc.span.end, BitPos::new(6, 4));
        assert_eq!(poc.span.effective_bits, 16);
        assert_eq!(report.tree.ebsp_escapes[0], 4);
        let mut w = MsbBitWriter::new();
        w.write_bit(true); // single short-term candidate implies index 0
        w.write_ue(2).unwrap();
        w.write_ue(1).unwrap();
        w.write_bits(3, 0b101).unwrap(); // index 2, MSB cycle present
        w.write_ue(1).unwrap();
        w.write_bits(3, 0).unwrap(); // index 0, no MSB cycle
        w.write_bits(16, 17).unwrap();
        w.write_bits(2, 0b10).unwrap(); // direct entry used, no MSB cycle
        let tree = checked_slice(&sets, w, 2);
        assert!(tree.find_by_path("short_term_ref_pic_set_idx").is_none());
        assert_eq!(
            tree.find_by_path("long_term_ref_pic[0].lt_idx_sps")
                .unwrap()
                .span
                .effective_bits,
            2
        );
        assert_eq!(
            tree.find_by_path("long_term_ref_pic[2].poc_lsb_lt")
                .unwrap()
                .value,
            SyntaxValue::UInt(17)
        );
    }

    #[test]
    fn long_term_cycles_accumulate_within_each_group_including_absent_deltas() {
        let sets = ReferenceSets {
            poc_lsb_bits: 8,
            short_term: vec![vec![]],
            long_term: Some(vec![(9, true), (7, false), (5, true)]),
        };
        let mut w = MsbBitWriter::new();
        w.write_bit(true); // sole SPS short-term set
        w.write_ue(3).unwrap();
        w.write_ue(3).unwrap();
        for (i, delta) in [Some(1), None, Some(2)].into_iter().enumerate() {
            w.write_bits(2, i as u64).unwrap();
            w.write_bit(delta.is_some());
            if let Some(delta) = delta {
                w.write_ue(delta).unwrap();
            }
        }
        // Reset before the first explicit entry, even with its flag clear.
        for (lsb, delta) in [(4, None), (3, Some(0)), (2, Some(2))] {
            w.write_bits(8, lsb).unwrap();
            w.write_bit(true);
            w.write_bit(delta.is_some());
            if let Some(delta) = delta {
                w.write_ue(delta).unwrap();
            }
        }
        let raw = w.into_ebsp_bytes();
        let rps = sets.decode_slice(&mut RbspBitReader::new(&raw)).unwrap();
        assert!(
            rps.long_term
                .iter()
                .map(|p| (p.poc_lsb, p.delta_msb_cycle, p.used))
                .eq([
                    (9, Some(1), true),
                    (7, None, false),
                    (5, Some(3), true),
                    (4, None, true),
                    (3, Some(0), true),
                    (2, Some(2), true),
                ])
        );
        let report = inspect_rbsp(Rps::SCHEMA.root, &raw, |b| sets.decode_slice(b));
        assert_eq!(report.parsed.unwrap(), rps);
        let field = report
            .tree
            .find_by_path("long_term_ref_pic[2].delta_poc_msb_cycle_lt")
            .unwrap();
        assert_eq!(field.value, SyntaxValue::UInt(2)); // wire delta, not cumulative
    }

    #[test]
    fn empty_and_single_long_term_tables_have_no_index_bits() {
        for table in [vec![], vec![(7, true)]] {
            let mut w = MsbBitWriter::new();
            w.write_bits(3, 0b011).unwrap(); // explicit empty short-term set
            if !table.is_empty() {
                w.write_ue(1).unwrap();
            }
            w.write_ue(1).unwrap();
            if !table.is_empty() {
                w.write_bit(false); // no MSB cycle for the sole SPS entry
            }
            w.write_bits(4, 10).unwrap();
            w.write_bits(2, 0b10).unwrap();
            let expected = 1 + table.len() as u32;
            let sets = ReferenceSets {
                poc_lsb_bits: 4,
                short_term: vec![],
                long_term: Some(table),
            };
            let tree = checked_slice(&sets, w, expected);
            assert!(tree.find_by_path("lt_idx_sps").is_none());
            assert!(
                tree.find_by_path("inter_ref_pic_set_prediction_flag")
                    .is_none()
            );
            assert_eq!(
                tree.find_by_path("num_long_term_sps").is_some(),
                expected == 2
            );
        }
    }

    #[test]
    fn invalid_counts_and_truncated_sps_are_pinned_to_the_failing_field() {
        for (values, field) in [
            (&[65][..], "num_short_term_ref_pic_sets"),
            (&[1, 16], "num_negative_pics"),
            (&[1, 15, 1], "num_positive_pics"),
            (&[1, 1, 0, 32768], "delta_poc_s0_minus1"),
            (&[0, 0, 33], "num_long_term_ref_pics_sps"), // ue(0) also encodes flag 1
        ] {
            let mut w = MsbBitWriter::new();
            for &v in values {
                w.write_ue(v).unwrap();
            }
            let raw = w.into_ebsp_bytes();
            let report = inspect_rbsp(Rps::SCHEMA.root, &raw, |b| ReferenceSets::decode_sps(b, 8));
            assert!(report.parsed.is_err());
            let node = report.tree.find_by_path(field).unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(report.tree.diagnostics[0].node_id, node.id);
        }
        let report = inspect_rbsp(Rps::SCHEMA.root, &[0xd0], |b| {
            ReferenceSets::decode_sps(b, 8)
        });
        let poc = report.tree.find_by_path("lt_ref_pic_poc_lsb_sps").unwrap();
        assert_eq!(poc.status, NodeStatus::Truncated);
        assert_eq!(poc.span.effective_bits, 3);
    }

    #[test]
    fn invalid_reference_indices_stop_at_the_offending_bits() {
        let sets = ReferenceSets {
            poc_lsb_bits: 8,
            short_term: vec![vec![]; 3],
            long_term: Some(vec![(0, false); 3]),
        };
        for (raw, field) in [
            (&[0xe0][..], "short_term_ref_pic_set_idx"), // 1 11
            (&[0x48], "delta_idx_minus1"),               // 0 1 00100
            (&[0x8b, 0x80], "lt_idx_sps"),               // 1 00 010 1 11
        ] {
            let report = inspect_rbsp(Rps::SCHEMA.root, raw, |b| sets.decode_slice(b));
            assert!(report.parsed.is_err());
            let node = report.tree.find_by_path(field).unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(report.tree.diagnostics[0].node_id, node.id);
        }
    }

    #[test]
    fn unused_short_term_entries_still_count_toward_the_picture_limit() {
        let sets = ReferenceSets {
            poc_lsb_bits: 8,
            short_term: vec![
                (1..=15)
                    .map(|delta_poc| ShortTermPic {
                        delta_poc,
                        used: false,
                    })
                    .collect(),
            ],
            long_term: Some(vec![]),
        };
        // A full candidate set leaves no room for a direct long-term picture.
        let report = inspect_rbsp(Rps::SCHEMA.root, &[0xa0], |b| sets.decode_slice(b));
        assert_eq!(
            report
                .tree
                .find_by_path("num_long_term_pics")
                .unwrap()
                .status,
            NodeStatus::Invalid
        );

        // Shifting by +1 and retaining every candidate would add a 16th entry.
        let mut w = MsbBitWriter::new();
        w.write_bits(5, 0b01101).unwrap(); // inline, predicted, offset zero, +1
        w.write_bits(16, 0xffff).unwrap();
        let raw = w.into_ebsp_bytes();
        let report = inspect_rbsp(Rps::SCHEMA.root, &raw, |b| sets.decode_slice(b));
        assert_eq!(
            report
                .tree
                .find_by_path("predicted_pic[15].used_by_curr_pic_flag")
                .unwrap()
                .status,
            NodeStatus::Invalid
        );
    }
}
