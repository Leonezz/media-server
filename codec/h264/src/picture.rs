//! AVC frame-picture order and reference lists (H.264 §§8.2.1, 8.2.4–5).
//! A caller supplies complete access units in decoding order and assigns the
//! opaque picture IDs. No decoded pixels or container timestamps are needed.

mod dpb;

use std::sync::Arc;

pub use codec_h26x::annexb::NalPlacement;
use tokio_util::bytes::Bytes;

use crate::{
    errors::{H264CodecError, H264CodecResult},
    nalu_type::NALUType,
    slice::{Mmco, ParameterSets, RefMarking, SliceHeader, SliceType},
    sps::Sps,
};
use dpb::Dpb;

/// Incremental picture boundaries for elementary streams without container
/// framing (H.264 §7.4.1.2). Keep configuration units independently addressable.
#[derive(Default)]
pub struct PictureBoundary {
    sets: ParameterSets,
    previous: Option<SliceHeader>,
    prefix: bool,
    suffix_allowed: bool,
}

impl PictureBoundary {
    /// Consume a NAL without its length or start code. A missing NAL breaks
    /// grouping without discarding the stream's parameter sets.
    pub fn observe(&mut self, nal: Bytes) -> NalPlacement {
        use NALUType::*;
        use NalPlacement::*;

        let previous = self.previous.take();
        let after_prefix = std::mem::take(&mut self.prefix);
        let suffix_allowed = std::mem::take(&mut self.suffix_allowed);
        let Some(&header) = nal.first() else {
            return Start;
        };
        let ty = NALUType::from_header_byte(header);
        match ty {
            SPS | PPS | SPSExtension => {
                self.sets.observe_bytes(nal);
            }
            AccessUnitDelimiter | SEI => {
                self.prefix = true;
                if ty == AccessUnitDelimiter {
                    return Start;
                }
            }
            IDRSlice | NonIDRSlice => {
                self.suffix_allowed = true;
                // Never guess picture identity from first_mb_in_slice alone.
                if let Ok((slice, _)) = self.sets.parse_slice(&nal) {
                    let same = previous.is_some_and(|prev| prev.same_picture(&slice));
                    self.previous = Some(slice);
                    if same {
                        return SamePicture;
                    }
                }
            }
            FillerData | EndOfSequence | EndOfStream if suffix_allowed => {
                self.suffix_allowed = true;
                return SamePicture;
            }
            _ if !ty.is_vcl() => return Start,
            _ => {}
        }
        if after_prefix { AfterPrefix } else { Start }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picture {
    pub frame_num: u16,
    /// PicOrderCnt used for list construction and prediction before MMCO 5.
    pub prediction_poc: i64,
    /// PicOrderCnt after decoded reference picture marking.
    pub poc: i64,
    pub is_reference: bool,
    /// In NAL order. Two slices of a picture may reorder their lists differently.
    pub slices: Vec<SliceReferences>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SliceReferences {
    pub slice_type: SliceType,
    /// Active reference slots for L0 and L1. Missing slots retain their indices.
    /// These are candidates, not evidence of use by an individual coded block.
    pub lists: [Vec<Option<u32>>; 2],
}

fn invalid(message: &str) -> H264CodecError {
    H264CodecError::SyntaxError(message.to_owned())
}

pub(super) fn max_frame_num(sps: &Sps) -> H264CodecResult<u32> {
    if sps.log2_max_frame_num_minus4 > 12 {
        return Err(invalid("invalid AVC frame_num width"));
    }
    Ok(1 << (sps.log2_max_frame_num_minus4 + 4))
}

/// A discontinuity requires a new random-access point. In particular the same
/// SPS ID can be reused with a different POC modulus or reference capacity.
fn same_sequence(a: &Sps, b: &Sps) -> bool {
    a.seq_parameter_set_id == b.seq_parameter_set_id
        && a.log2_max_frame_num_minus4 == b.log2_max_frame_num_minus4
        && a.pic_order_cnt_type == b.pic_order_cnt_type
        && a.log2_max_pic_order_cnt_lsb_minus4 == b.log2_max_pic_order_cnt_lsb_minus4
        && a.pic_order_cnt_type_1 == b.pic_order_cnt_type_1
        && a.max_num_ref_frames == b.max_num_ref_frames
        && a.pic_width_in_mbs_minus1 == b.pic_width_in_mbs_minus1
        && a.pic_height_in_map_units_minus1 == b.pic_height_in_map_units_minus1
        && a.frame_mbs_only() == b.frame_mbs_only()
        && a.frame_cropping == b.frame_cropping
        && a.get_chroma_format_idc() == b.get_chroma_format_idc()
        && a.get_bit_depth_luma_minus8() == b.get_bit_depth_luma_minus8()
        && a.get_bit_depth_chroma_minus8() == b.get_bit_depth_chroma_minus8()
}

/// One independent tracker per elementary stream. Cloning snapshots only
/// retains the current sequence and the bounded set of reference pictures.
#[derive(Debug, Default, Clone)]
pub struct PictureTracker {
    sequence: Option<Arc<Sps>>,
    order: OrderState,
    dpb: Dpb,
}

impl PictureTracker {
    /// Consume the slices of one picture. An incomplete or unsupported
    /// AU invalidates the chain rather than attributing later slots to stale IDs.
    pub fn push<'a>(
        &mut self,
        id: u32,
        slices: impl IntoIterator<Item = H264CodecResult<(SliceHeader, &'a Sps)>>,
    ) -> H264CodecResult<Picture> {
        let result = self.advance(id, slices.into_iter());
        if result.is_err() {
            *self = Self::default();
        }
        result
    }

    fn advance<'a>(
        &mut self,
        id: u32,
        mut slices: impl Iterator<Item = H264CodecResult<(SliceHeader, &'a Sps)>>,
    ) -> H264CodecResult<Picture> {
        let (first, sps) = slices.next().ok_or_else(|| invalid("no AVC slices"))??;
        if first.redundant_pic_cnt != 0 {
            return Err(invalid("missing primary AVC coded picture"));
        }
        if first.field_pic_flag == Some(true) {
            return Err(invalid("AVC field picture reference lists are unsupported"));
        }
        if sps.max_num_ref_frames > 16 {
            return Err(invalid("AVC reference capacity exceeds 16 frames"));
        }
        if first.idr_pic_id.is_some() {
            if first.frame_num != 0 {
                return Err(invalid("nonzero frame_num on AVC IDR"));
            }
            self.sequence = Some(Arc::new(sps.clone()));
            self.order = OrderState::default();
            self.dpb = Dpb::default();
        } else {
            let Some(previous) = self.sequence.as_deref() else {
                return Err(invalid("no preceding complete AVC IDR"));
            };
            if !same_sequence(previous, sps) {
                return Err(invalid("AVC sequence changed without IDR"));
            }
        }
        let (prediction_poc, poc) = self.order.next(&first, sps)?;
        let mut picture = Picture {
            frame_num: first.frame_num,
            prediction_poc,
            poc,
            is_reference: first.nal_ref_idc != 0,
            slices: Vec::new(),
        };
        let mut has_origin = false;
        let mut add = |slice: &SliceHeader| -> H264CodecResult<()> {
            has_origin |= slice.redundant_pic_cnt == 0 && slice.first_mb_in_slice == 0;
            picture.slices.push(SliceReferences {
                slice_type: slice.slice_type,
                lists: self.dpb.lists(slice, sps, prediction_poc)?,
            });
            Ok(())
        };
        add(&first)?;
        for next in slices {
            let (slice, active) = next?;
            if !first.same_picture(&slice)
                || first.marking != slice.marking
                || (!std::ptr::eq(sps, active) && !same_sequence(sps, active))
            {
                return Err(invalid("inconsistent AVC slices in one access unit"));
            }
            add(&slice)?;
        }
        if !has_origin {
            return Err(invalid("missing AVC slice containing macroblock zero"));
        }
        // Every slice must see the same pre-picture DPB. Apply MMCO only once.
        self.dpb.mark(&first, sps, poc, id)?;
        Ok(picture)
    }
}

#[derive(Debug, Default, Clone)]
struct OrderState {
    // Types 1 and 2 use the preceding picture, type 0 only the preceding reference.
    previous_frame: u16,
    frame_offset: i64,
    previous_reference: u16,
    previous_msb: i64,
    previous_lsb: i64,
    highest_poc: i64,
}

impl OrderState {
    /// Return order counts before and after MMCO 5. Use wider intermediates
    /// for signed Exp-Golomb offsets and check the resulting field counts.
    fn next(&mut self, h: &SliceHeader, sps: &Sps) -> H264CodecResult<(i64, i64)> {
        let modulus = max_frame_num(sps)?;
        let reference = h.nal_ref_idc != 0;
        let idr = h.idr_pic_id.is_some();
        if !idr {
            let expected = (u32::from(self.previous_reference) + 1) % modulus;
            if h.frame_num == self.previous_reference {
                return Err(invalid("AVC frame_num repeats the previous reference"));
            }
            if u32::from(h.frame_num) != expected {
                // Do not infer a slot from a captured frame when a non-existing
                // picture would have been inserted by §8.2.5.2.
                return Err(invalid(if sps.gaps_in_frame_num_value_allowed_flag {
                    "AVC frame_num gaps with non-existing pictures are unsupported"
                } else {
                    "unexpected AVC frame_num gap"
                }));
            }
        }
        if self.previous_frame > h.frame_num {
            self.frame_offset = self
                .frame_offset
                .checked_add(i64::from(modulus))
                .ok_or_else(|| invalid("AVC frame number overflow"))?;
        }
        let number = i128::from(self.frame_offset) + i128::from(h.frame_num);
        let (top, bottom) = match sps.pic_order_cnt_type {
            0 => {
                let width = sps
                    .log2_max_pic_order_cnt_lsb_minus4
                    .filter(|w| *w <= 12)
                    .ok_or_else(|| invalid("invalid AVC POC width"))?;
                let max = 1i64 << (width + 4);
                let lsb = i64::from(
                    h.pic_order_cnt_lsb
                        .ok_or_else(|| invalid("missing POC LSB"))?,
                );
                let diff = lsb - self.previous_lsb;
                let msb = self.previous_msb
                    + if diff <= -max / 2 {
                        max
                    } else if diff > max / 2 {
                        -max
                    } else {
                        0
                    };
                if reference {
                    self.previous_msb = msb;
                    self.previous_lsb = lsb;
                }
                let top = i128::from(msb + lsb);
                (top, top + i128::from(h.delta_pic_order_cnt_bottom))
            }
            1 => {
                let params = sps
                    .pic_order_cnt_type_1
                    .as_ref()
                    .ok_or_else(|| invalid("missing AVC POC cycle"))?;
                let offsets = &params.offset_for_ref_frame;
                let absolute = (number - i128::from(!reference)).max(0);
                let mut expected = 0i128;
                if !offsets.is_empty() && absolute > 0 {
                    let period = offsets.len() as i128;
                    let sum = |a: &[i64]| a.iter().copied().map(i128::from).sum::<i128>();
                    let cycles = (absolute - 1) / period;
                    let last = ((absolute - 1) % period) as usize;
                    expected = cycles
                        .checked_mul(sum(offsets))
                        .and_then(|n| n.checked_add(sum(&offsets[..=last])))
                        .ok_or_else(|| invalid("AVC POC cycle overflow"))?;
                }
                if !reference {
                    expected += i128::from(params.offset_for_non_ref_pic);
                }
                let top = expected + i128::from(h.delta_pic_order_cnt[0]);
                (
                    top,
                    top + i128::from(params.offset_for_top_to_bottom_field)
                        + i128::from(h.delta_pic_order_cnt[1]),
                )
            }
            2 => {
                if !reference && self.previous_frame == h.frame_num {
                    return Err(invalid(
                        "consecutive non-reference AVC pictures with POC type 2",
                    ));
                }
                let n = 2 * number - i128::from(!reference);
                (n, n)
            }
            _ => return Err(invalid("invalid AVC pic_order_cnt_type")),
        };
        let field = |n| {
            i32::try_from(n)
                .map(i64::from)
                .map_err(|_| invalid("AVC POC out of range"))
        };
        let top = field(top)?;
        let before = top.min(field(bottom)?);
        if idr && before != 0 {
            return Err(invalid("nonzero AVC IDR picture order count"));
        }
        self.previous_frame = h.frame_num;
        if reference {
            self.previous_reference = h.frame_num;
        }
        if matches!(&h.marking, RefMarking::Adaptive(ops) if ops.contains(&Mmco::Reset)) {
            if before <= self.highest_poc {
                return Err(invalid(
                    "AVC MMCO 5 picture precedes an earlier decoded picture",
                ));
            }
            *self = Self {
                previous_lsb: top - before,
                ..Self::default()
            };
            Ok((before, 0))
        } else {
            self.highest_poc = self.highest_poc.max(before);
            Ok((before, before))
        }
    }
}

#[cfg(test)]
mod tests {
    use wire_codec::{BitWrite, MsbBitWriter, RbspBitReader};

    use super::*;
    use crate::sps::PicOrderCntType1;

    // libx264, 128x96, ref=2, bframes=2, b-pyramid=none and slices=2.
    // Only the NAL prefixes through the end of slice_header are needed.
    const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0xcf, 0xcc];
    const P: &[u8] = &[0x41, 0x9a, 0x26, 0xc8, 0x4b, 0xff];
    const B: &[u8] = &[0x01, 0x9e, 0x42, 0xf2, 0x16, 0xff];

    fn sets() -> ParameterSets {
        let mut sets = ParameterSets::default();
        for nal in [
            &[
                0x67, 0x64, 0, 0x0a, 0xac, 0xd3, 8, 0x36, 0xc0, 0x44, 0, 0, 3, 0, 4, 0, 0, 3, 0,
                0xc8, 0x3c, 0x48, 0x94, 0xe0,
            ][..],
            &[0x68, 0xea, 0xa3, 0xcb, 0x22, 0xc0],
        ] {
            assert!(sets.observe_bytes(Bytes::copy_from_slice(nal)));
        }
        sets
    }

    pub(super) fn fixture() -> (SliceHeader, Sps) {
        let sets = sets();
        let (header, sps) = sets.parse_slice(IDR).unwrap();
        (header, sps.clone())
    }

    #[test]
    fn redundant_slice_can_change_pps_without_advancing_the_picture() {
        let (primary, sps) = fixture();
        let mut redundant = primary.clone();
        redundant.pic_parameter_set_id += 1;
        assert!(!primary.same_picture(&redundant));
        redundant.redundant_pic_cnt = 1;
        assert!(primary.same_picture(&redundant));
        let mut tracker = PictureTracker::default();
        assert!(tracker.push(0, [Ok((redundant.clone(), &sps))]).is_err());
        let picture = tracker
            .push(1, [Ok((primary, &sps)), Ok((redundant, &sps))])
            .unwrap();
        assert_eq!(picture.slices.len(), 2);
        assert_eq!(picture.poc, 0);
    }

    #[test]
    fn slices_share_the_pre_picture_dpb_and_only_advance_once() {
        let sets = sets();
        let mut tracker = PictureTracker::default();
        for (id, nal, second, poc) in [
            (7, IDR, &[0x65, 0x0c, 0x88, 0x84, 0, 0x67, 0xff][..], 0),
            (11, P, &[0x41, 0x0c, 0x9a, 0x26, 0xc8, 0x5f, 0xff], 6),
            (13, B, &[0x01, 0x0c, 0x9e, 0x42, 0xf2, 0x15, 0xff], 2),
        ] {
            let picture = tracker
                .push(id, [nal, second].map(|n| sets.parse_slice(n)))
                .unwrap();
            assert_eq!(picture.poc, poc);
            assert_eq!(picture.prediction_poc, poc);
            assert_eq!(picture.slices.len(), 2);
            assert_eq!(picture.slices[0], picture.slices[1]);
            if id == 13 {
                assert!(!picture.is_reference);
                assert_eq!(picture.slices[0].lists, [vec![Some(7)], vec![Some(11)]]);
            }
        }
    }

    #[test]
    fn malformed_or_unsupported_picture_invalidates_until_next_idr() {
        let sets = sets();
        let mut tracker = PictureTracker::default();
        assert!(tracker.push(0, [sets.parse_slice(P)]).is_err());
        for bad in [0, 1, 2, 3] {
            tracker.push(1, [sets.parse_slice(IDR)]).unwrap();
            let (mut h, s) = sets.parse_slice(P).unwrap();
            match bad {
                0 => h.field_pic_flag = Some(true),
                1 => h.frame_num = 4,
                2 => h.first_mb_in_slice = 4,
                _ => {
                    assert!(tracker.push(2, [Ok((h, s)), sets.parse_slice(B)]).is_err());
                    assert!(tracker.push(3, [sets.parse_slice(P)]).is_err());
                    continue;
                }
            }
            assert!(tracker.push(2, [Ok((h, s))]).is_err());
            assert!(tracker.push(3, [sets.parse_slice(P)]).is_err());
        }
        tracker.push(4, [sets.parse_slice(IDR)]).unwrap();
        let p = tracker.push(5, [sets.parse_slice(P)]).unwrap();
        assert_eq!(p.slices[0].lists[0], [Some(4)]);
    }

    #[test]
    fn type_zero_wrap_non_reference_and_mmco_five() {
        let (mut h, mut s) = fixture();
        s.log2_max_pic_order_cnt_lsb_minus4 = Some(0);
        let mut order = OrderState::default();
        order.next(&h, &s).unwrap();
        h.idr_pic_id = None;
        for (frame, lsb, r, expected) in [
            (1, 8, 1, 8),
            (2, 14, 1, 14),
            (3, 2, 1, 18),
            (4, 11, 0, 11),
            (4, 8, 1, 24),
        ] {
            h.frame_num = frame;
            h.nal_ref_idc = r;
            h.pic_order_cnt_lsb = Some(lsb);
            assert_eq!(order.next(&h, &s).unwrap(), (expected, expected));
        }
        h.marking = RefMarking::Adaptive(vec![Mmco::Reset]);
        h.frame_num = 5;
        h.delta_pic_order_cnt_bottom = -2;
        h.pic_order_cnt_lsb = Some(10);
        assert!(order.clone().next(&h, &s).is_err());
        h.pic_order_cnt_lsb = Some(12);
        assert_eq!(order.next(&h, &s).unwrap(), (26, 0));
        h.pic_order_cnt_lsb = Some(10);
        h.frame_num = 1;
        h.marking = RefMarking::Sliding;
        h.delta_pic_order_cnt_bottom = 0;
        assert_eq!(order.next(&h, &s).unwrap(), (10, 10));
    }

    #[test]
    fn invalid_idr_order_and_non_reference_duplicate_frame_num_are_rejected() {
        let (mut h, s) = fixture();
        h.pic_order_cnt_lsb = Some(1);
        let mut order = OrderState::default();
        assert!(order.clone().next(&h, &s).is_err());
        h.delta_pic_order_cnt_bottom = -1;
        assert_eq!(order.next(&h, &s).unwrap(), (0, 0));
        h.nal_ref_idc = 0;
        h.idr_pic_id = None;
        assert!(order.next(&h, &s).is_err());
    }

    #[test]
    fn type_one_cycles_non_reference_deltas_and_field_minimum() {
        let (mut h, mut s) = fixture();
        let mut w = MsbBitWriter::new();
        w.write_bit(false);
        w.write_se(-1).unwrap();
        w.write_se(1).unwrap();
        w.write_ue(2).unwrap();
        w.write_se(2).unwrap();
        w.write_se(4).unwrap();
        w.write_rbsp_trailing_bits();
        s.pic_order_cnt_type = 1;
        s.pic_order_cnt_type_1 = Some(
            PicOrderCntType1::decode_bits_cursor(&mut RbspBitReader::new(&w.into_ebsp_bytes()))
                .unwrap(),
        );
        let mut order = OrderState::default();
        for (frame, r, delta, poc) in [
            (0, 1, [0, 0], 0),
            (1, 1, [0, 0], 2),
            (2, 0, [0, 0], 1),
            (2, 1, [2, -4], 5),
            (3, 1, [0, 0], 8),
        ] {
            h.frame_num = frame;
            h.idr_pic_id = (frame == 0).then_some(0);
            h.nal_ref_idc = r;
            h.delta_pic_order_cnt = delta;
            assert_eq!(order.next(&h, &s).unwrap(), (poc, poc));
        }
    }

    #[test]
    fn type_two_uses_previous_picture_for_frame_num_wrap() {
        let (mut h, mut s) = fixture();
        s.pic_order_cnt_type = 2;
        let mut order = OrderState::default();
        for n in 0..=17 {
            h.frame_num = n % 16;
            h.idr_pic_id = (n == 0).then_some(0);
            let expected = i64::from(n) * 2;
            if n == 16 {
                h.nal_ref_idc = 0;
                assert_eq!(order.next(&h, &s).unwrap().0, expected - 1);
                assert!(order.next(&h, &s).is_err());
            }
            h.nal_ref_idc = 1;
            assert_eq!(order.next(&h, &s).unwrap().0, expected);
        }
    }
}
