//! AVC frame-picture order and reference lists (H.264 §§8.2.1, 8.2.4–5).
//! A caller supplies complete access units in decoding order and assigns the
//! opaque picture IDs. No decoded pixels or container timestamps are needed.

mod boundary;
mod dpb;

use std::sync::Arc;

pub use boundary::PictureBoundary;
pub use codec_h26x::annexb::NalPlacement;

use crate::{
    errors::{H264CodecError, H264CodecResult},
    slice::{RefMarking, SliceHeader, SliceType},
    sps::Sps,
};
use dpb::Dpb;
pub use dpb::Slot as ReferenceSlot;

/// One retained storage unit. A partially marked frame still occupies
/// one slot, but can only be used for prediction of coded fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetainedReference {
    pub id: u32,
    pub slot: ReferenceSlot,
    pub only_field: Option<Parity>,
}

/// Reference marking in decoding order, including operations applied
/// between the two access units of a complementary pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PictureMarking {
    Frame(RefMarking),
    Fields {
        first: Parity,
        markings: [RefMarking; 2],
    },
}

impl PictureMarking {
    pub fn first(&self) -> &RefMarking {
        match self {
            Self::Frame(marking) => marking,
            Self::Fields { markings, .. } => &markings[0],
        }
    }
}

fn marked_fields(fields: [i64; 2], before: i64, after: i64) -> [i64; 2] {
    fields.map(|value| value - before + after)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picture {
    /// Signalled frame_num of the first coded picture, before any MMCO 5.
    pub frame_num: u16,
    /// PicOrderCnt before marking. Across an MMCO 5 boundary this is
    /// the resetting picture's POC, independent of the following field.
    pub prediction_poc: i64,
    /// TopFieldOrderCnt and BottomFieldOrderCnt before marking. MBAFF
    /// uses both independently for direct and implicit weighted prediction.
    pub prediction_fields: [i64; 2],
    /// PicOrderCnt after decoded reference picture marking.
    pub poc: i64,
    /// VUI of the SPS used by this picture's first slice.
    pub video_signal: Option<codec_h26x::VideoSignal>,
    pub is_reference: bool,
    pub marking: PictureMarking,
    /// In NAL order. Two slices of a picture may reorder their lists differently.
    pub slices: Vec<SliceReferences>,
}

#[cfg(feature = "decode")]
impl Picture {
    pub(crate) fn marked_fields(&self) -> [i64; 2] {
        match &self.marking {
            PictureMarking::Frame(_) => {
                marked_fields(self.prediction_fields, self.prediction_poc, self.poc)
            }
            PictureMarking::Fields { first, markings } => {
                let mut fields = self.prediction_fields;
                if markings[0].has_mmco5() {
                    // Only the first field was reset. The second was already
                    // decoded in the new POC domain.
                    fields[*first as usize] = 0;
                }
                fields
            }
        }
    }
}

/// A list records how the reference was marked when the slice started.
/// A command between two fields can promote an already stored surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReferenceClass {
    ShortTerm,
    LongTerm,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReferenceTarget {
    pub id: u32,
    pub field: Option<Parity>,
    pub class: ReferenceClass,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SliceReferences {
    pub colour_plane_id: Option<u8>,
    pub slice_type: SliceType,
    /// Active reference slots for L0 and L1. Missing slots retain their indices.
    /// These are candidates, not evidence of use by an individual coded block.
    pub lists: [Vec<Option<ReferenceTarget>>; 2],
    field: Option<Parity>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Parity {
    Top,
    Bottom,
}

impl Parity {
    pub fn other(self) -> Self {
        match self {
            Self::Top => Self::Bottom,
            Self::Bottom => Self::Top,
        }
    }
    fn of(h: &SliceHeader) -> H264CodecResult<Self> {
        match h.bottom_field_flag {
            Some(false) => Ok(Self::Top),
            Some(true) => Ok(Self::Bottom),
            None => Err(invalid("missing AVC field parity")),
        }
    }
}

impl SliceReferences {
    /// Independent field slices select one field per active slot. MBAFF
    /// slices still use a frame list and expand it per macroblock pair.
    pub fn field(&self) -> Option<Parity> {
        self.field
    }

    pub fn target_field(&self, list: usize, index: usize) -> Option<Parity> {
        self.lists.get(list)?.get(index)?.as_ref()?.field
    }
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
        && a.gaps_in_frame_num_value_allowed_flag == b.gaps_in_frame_num_value_allowed_flag
        && a.pic_width_in_mbs_minus1 == b.pic_width_in_mbs_minus1
        && a.pic_height_in_map_units_minus1 == b.pic_height_in_map_units_minus1
        && a.frame_mbs_only() == b.frame_mbs_only()
        && a.mb_adaptive_frame_field_flag == b.mb_adaptive_frame_field_flag
        && a.frame_cropping == b.frame_cropping
        && a.get_chroma_format_idc() == b.get_chroma_format_idc()
        && a.separate_colour_planes() == b.separate_colour_planes()
        && a.get_bit_depth_luma_minus8() == b.get_bit_depth_luma_minus8()
        && a.get_bit_depth_chroma_minus8() == b.get_bit_depth_chroma_minus8()
}

/// §7.4.1.2. Ordinary FMO pictures may deliver macroblock zero late.
/// With separate colour planes the order is checked within each plane.
/// Crossing from Cr to Y, for example, does not start a new picture.
struct SliceOrigins {
    separate: bool,
    last: [Option<u64>; 3],
}

impl SliceOrigins {
    fn new(sps: &Sps) -> Self {
        Self {
            separate: sps.separate_colour_planes(),
            last: [None; 3],
        }
    }

    fn observe(&mut self, slice: &SliceHeader) -> H264CodecResult<()> {
        if slice.redundant_pic_cnt != 0 {
            return Ok(());
        }
        let start = slice.first_mb_in_slice;
        match (self.separate, slice.colour_plane_id) {
            (false, None) => {
                if start == 0 {
                    self.last[0] = Some(start);
                }
            }
            (true, Some(plane @ 0..=2)) => {
                let last = &mut self.last[usize::from(plane)];
                if last.map_or(start != 0, |previous| start <= previous) {
                    return Err(invalid("invalid AVC slice order within a colour plane"));
                }
                *last = Some(start);
            }
            _ => return Err(invalid("inconsistent AVC colour plane")),
        }
        Ok(())
    }

    fn complete(&self) -> bool {
        self.last[0].is_some() && (!self.separate || self.last[1..].iter().all(Option::is_some))
    }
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
    /// Retained frame IDs and their stored FrameNum or LongTermFrameIdx.
    /// Iteration order is independent of the active reference lists.
    pub fn retained_references(&self) -> impl Iterator<Item = RetainedReference> + '_ {
        self.dpb.entries()
    }

    /// Consume the slices of one picture. An incomplete or unsupported
    /// AU invalidates the chain rather than attributing later slots to stale IDs.
    pub fn push<'a>(
        &mut self,
        id: u32,
        slices: impl IntoIterator<Item = H264CodecResult<(SliceHeader, &'a Sps)>>,
    ) -> H264CodecResult<Picture> {
        self.push_with_gaps(id, slices, |_| {})
    }

    #[cfg(feature = "decode")]
    pub(crate) fn reference_count(&self) -> usize {
        self.dpb.len()
    }

    /// Annex C.4.2 can bump earlier output before the current picture's
    /// marking operations. Publish this intermediate state only to the
    /// decoder's transaction, never as a captured picture.
    pub(crate) fn push_with_gaps<'a>(
        &mut self,
        id: u32,
        slices: impl IntoIterator<Item = H264CodecResult<(SliceHeader, &'a Sps)>>,
        on_gap: impl FnOnce(&Self),
    ) -> H264CodecResult<Picture> {
        let result = self.advance(id, slices.into_iter(), on_gap);
        if result.is_err() {
            *self = Self::default();
        }
        result
    }

    fn advance<'a>(
        &mut self,
        id: u32,
        mut slices: impl Iterator<Item = H264CodecResult<(SliceHeader, &'a Sps)>>,
        on_gap: impl FnOnce(&Self),
    ) -> H264CodecResult<Picture> {
        let (first, sps) = slices.next().ok_or_else(|| invalid("no AVC slices"))??;
        if first.redundant_pic_cnt != 0 {
            return Err(invalid("missing primary AVC coded picture"));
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
            if self.dpb.entries().any(|r| r.id == id) {
                return Err(invalid("duplicate AVC reference identity"));
            }
            if self.order.fill_gap(first.frame_num, sps, &mut self.dpb)? {
                on_gap(self);
            }
        }
        if first.field_pic_flag == Some(true) {
            return self.fields(id, first, sps, slices);
        }
        let order = self.order.next(&first, sps)?;
        let (prediction_poc, poc) = order.frames();
        let mut lists = Vec::new();
        let mut origins = SliceOrigins::new(sps);
        let mut add = |slice: &SliceHeader| -> H264CodecResult<()> {
            origins.observe(slice)?;
            lists.push(SliceReferences {
                colour_plane_id: slice.colour_plane_id,
                slice_type: slice.slice_type,
                field: None,
                lists: self.dpb.lists(slice, sps, prediction_poc)?,
            });
            Ok(())
        };
        add(&first)?;
        for next in slices {
            let (slice, active) = next?;
            if !first.same_picture(&slice)
                || first.slice_group_change_cycle != slice.slice_group_change_cycle
                || first.marking != slice.marking
                || first.no_output_of_prior_pics_flag != slice.no_output_of_prior_pics_flag
                || (!std::ptr::eq(sps, active) && !same_sequence(sps, active))
            {
                return Err(invalid("inconsistent AVC slices in one access unit"));
            }
            add(&slice)?;
        }
        if !origins.complete() {
            return Err(invalid("missing AVC slice containing macroblock zero"));
        }
        // Every slice must see the same pre-picture DPB. Apply MMCO only once.
        self.dpb.mark(
            &first,
            sps,
            marked_fields(order.fields, prediction_poc, poc),
            id,
        )?;
        Ok(Picture {
            video_signal: sps.video_signal(),
            frame_num: first.frame_num,
            prediction_poc,
            prediction_fields: order.fields,
            poc,
            is_reference: first.nal_ref_idc != 0,
            marking: PictureMarking::Frame(first.marking),
            slices: lists,
        })
    }

    // A pair consumes one output identity. Build lists for its second
    // field only after applying first-field marking. The complete pair
    // still occupies one slot in the reference store.
    fn fields<'a>(
        &mut self,
        id: u32,
        first: SliceHeader,
        sps: &'a Sps,
        rest: impl Iterator<Item = H264CodecResult<(SliceHeader, &'a Sps)>>,
    ) -> H264CodecResult<Picture> {
        if sps.frame_mbs_only() {
            return Err(invalid("field in frame-only AVC sequence"));
        }
        let reference = first.nal_ref_idc != 0;
        let frame_num = first.frame_num;
        let mut header = first;
        let first_parity = Parity::of(&header)?;
        let mut parity = first_parity;
        let order = self.order.next(&header, sps)?;
        let mut poc = order.fields[parity as usize];
        let mut fields = [0; 2];
        fields[parity as usize] = order.marked;
        let mut lists = vec![self.dpb.field_lists(&header, sps, poc, parity)?];
        let mut origins = SliceOrigins::new(sps);
        origins.observe(&header)?;
        let mut original_marking = None;
        for slice in rest {
            let (slice, active) = slice?;
            if !std::ptr::eq(sps, active) && !same_sequence(sps, active) {
                return Err(invalid("inconsistent AVC field sequence"));
            }
            let slice = if header.same_picture(&slice) {
                if slice.slice_group_change_cycle != header.slice_group_change_cycle
                    || slice.marking != header.marking
                    || slice.no_output_of_prior_pics_flag != header.no_output_of_prior_pics_flag
                {
                    return Err(invalid("inconsistent AVC field marking"));
                }
                &slice
            } else {
                if original_marking.is_some()
                    || !origins.complete()
                    || !header.complementary_field(&slice)
                    || slice.redundant_pic_cnt != 0
                {
                    return Err(invalid("inconsistent complementary AVC fields"));
                }
                self.dpb.mark(&header, sps, fields, id)?;
                original_marking = Some(header.marking);
                parity = parity.other();
                poc = self.order.advance(&slice, sps, true)?.marked;
                fields[parity as usize] = poc;
                header = slice;
                origins = SliceOrigins::new(sps);
                &header
            };
            origins.observe(slice)?;
            lists.push(self.dpb.field_lists(slice, sps, poc, parity)?);
        }
        if !origins.complete() {
            return Err(invalid("incomplete complementary AVC fields"));
        }
        let first_marking = original_marking.ok_or_else(|| invalid("missing second AVC field"))?;
        let poc = fields[0].min(fields[1]);
        let mut prediction_fields = fields;
        prediction_fields[first_parity as usize] = order.fields[first_parity as usize];
        let prediction_poc = if first_marking.has_mmco5() {
            prediction_fields[first_parity as usize]
        } else {
            poc
        };
        if reference {
            self.dpb.finish_pair(&header, sps, fields, id)?;
        }
        Ok(Picture {
            video_signal: sps.video_signal(),
            frame_num,
            prediction_poc,
            prediction_fields,
            poc,
            is_reference: reference,
            marking: PictureMarking::Fields {
                first: first_parity,
                markings: [first_marking, header.marking],
            },
            slices: lists,
        })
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

#[derive(Clone, Copy, Debug)]
struct OrderCounts {
    fields: [i64; 2],
    marked: i64,
}

impl OrderCounts {
    fn frames(self) -> (i64, i64) {
        (self.fields[0].min(self.fields[1]), self.marked)
    }
}

impl OrderState {
    fn field(n: i128) -> H264CodecResult<i64> {
        i32::try_from(n)
            .map(i64::from)
            .map_err(|_| invalid("AVC POC out of range"))
    }

    fn type_one(
        sps: &Sps,
        number: i128,
        reference: bool,
        delta: [i64; 2],
    ) -> H264CodecResult<(i128, i128)> {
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
        let top = expected + i128::from(delta[0]);
        Ok((
            top,
            top + i128::from(params.offset_for_top_to_bottom_field) + i128::from(delta[1]),
        ))
    }

    /// §8.2.5.2. Only the final reference window can survive a long gap.
    /// For POC type 1, every cycle adds a fixed offset to each position,
    /// so its first and last occurrences suffice to check field extrema
    /// and preserve the high-water mark used by MMCO 5.
    fn fill_gap(&mut self, current: u16, sps: &Sps, dpb: &mut Dpb) -> H264CodecResult<bool> {
        let modulus = max_frame_num(sps)?;
        if u32::from(current) >= modulus {
            return Err(invalid("AVC frame_num exceeds SPS width"));
        }
        if current == self.previous_reference {
            return Ok(false);
        }
        let first = (u32::from(self.previous_reference) + 1) % modulus;
        let count = (u32::from(current) + modulus - first) % modulus;
        dpb.check_frame_numbers(first, count, modulus)?;
        if count == 0 {
            return Ok(false);
        }
        if !sps.gaps_in_frame_num_value_allowed_flag {
            return Err(invalid("unexpected AVC frame_num gap"));
        }
        let mut start = self.frame_offset + i64::from(first);
        if u32::from(self.previous_frame) > first {
            start += i64::from(modulus);
        }
        let period = sps
            .pic_order_cnt_type_1
            .as_ref()
            .map_or(1, |p| p.offset_for_ref_frame.len().max(1) as u32);
        let keep = count.saturating_sub(sps.max_num_ref_frames.max(1) as u32);
        let tail = keep.min(count.saturating_sub(period));
        for i in (0..period.min(tail)).chain(tail..count) {
            let number = i128::from(start) + i128::from(i);
            let fields = match sps.pic_order_cnt_type {
                0 => None,
                1 => {
                    let (top, bottom) = Self::type_one(sps, number, true, [0, 0])?;
                    Some([Self::field(top)?, Self::field(bottom)?])
                }
                2 => Some([Self::field(2 * number)?; 2]),
                _ => return Err(invalid("invalid AVC pic_order_cnt_type")),
            };
            if let Some([top, bottom]) = fields {
                self.highest_poc = self.highest_poc.max(top.min(bottom));
            }
            if i >= keep {
                dpb.infer(((first + i) % modulus) as u16, sps, fields)?;
            }
        }
        let last = start + i64::from(count) - 1;
        self.previous_reference = (last % i64::from(modulus)) as u16;
        self.previous_frame = self.previous_reference;
        if sps.pic_order_cnt_type != 0 {
            self.frame_offset = Self::field(i128::from(last - i64::from(self.previous_reference)))?;
        }
        Ok(true)
    }

    /// Return order counts before and after MMCO 5. Use wider intermediates
    /// for signed Exp-Golomb offsets and check the resulting field counts.
    fn next(&mut self, h: &SliceHeader, sps: &Sps) -> H264CodecResult<OrderCounts> {
        self.advance(h, sps, false)
    }
    fn advance(
        &mut self,
        h: &SliceHeader,
        sps: &Sps,
        second: bool,
    ) -> H264CodecResult<OrderCounts> {
        let modulus = max_frame_num(sps)?;
        let reference = h.nal_ref_idc != 0;
        let idr = h.idr_pic_id.is_some();
        if !idr && !second {
            let expected = (u32::from(self.previous_reference) + 1) % modulus;
            if h.frame_num == self.previous_reference {
                return Err(invalid("AVC frame_num repeats the previous reference"));
            }
            if u32::from(h.frame_num) != expected {
                return Err(invalid("unexpected AVC frame_num gap"));
            }
        }
        if sps.pic_order_cnt_type != 0 && self.previous_frame > h.frame_num {
            self.frame_offset = Self::field(i128::from(self.frame_offset) + i128::from(modulus))?;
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
            1 => Self::type_one(sps, number, reference, h.delta_pic_order_cnt)?,
            2 => {
                if !reference && !second && self.previous_frame == h.frame_num {
                    return Err(invalid(
                        "consecutive non-reference AVC pictures with POC type 2",
                    ));
                }
                let n = 2 * number - i128::from(!reference);
                (n, n)
            }
            _ => return Err(invalid("invalid AVC pic_order_cnt_type")),
        };
        let top = Self::field(top)?;
        let bottom = Self::field(bottom)?;
        let before = match h.bottom_field_flag {
            Some(false) => top,
            Some(true) => bottom,
            None => top.min(bottom),
        };
        if idr && before != 0 {
            return Err(invalid("nonzero AVC IDR picture order count"));
        }
        self.previous_frame = h.frame_num;
        if reference {
            self.previous_reference = h.frame_num;
        }
        if h.marking.has_mmco5() {
            if before <= self.highest_poc {
                return Err(invalid(
                    "AVC MMCO 5 picture precedes an earlier decoded picture",
                ));
            }
            *self = Self {
                // §8.2.1.1. A previous bottom field contributes zero.
                previous_lsb: if h.bottom_field_flag == Some(true) {
                    0
                } else {
                    top - before
                },
                ..Self::default()
            };
            Ok(OrderCounts {
                fields: [top, bottom],
                marked: 0,
            })
        } else {
            self.highest_poc = self.highest_poc.max(before);
            Ok(OrderCounts {
                fields: [top, bottom],
                marked: before,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use wire_codec::{BitWrite, MsbBitWriter, RbspBitReader};

    use super::*;
    use crate::{
        slice::{AvcParameterSets, Mmco},
        sps::PicOrderCntType1,
    };

    pub(super) fn ids(lists: &[Vec<Option<ReferenceTarget>>; 2]) -> [Vec<Option<u32>>; 2] {
        std::array::from_fn(|i| lists[i].iter().map(|entry| entry.map(|r| r.id)).collect())
    }

    // libx264, 128x96, ref=2, bframes=2, b-pyramid=none and slices=2.
    // Only the NAL prefixes through the end of slice_header are needed.
    const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0xcf, 0xcc];
    const P: &[u8] = &[0x41, 0x9a, 0x26, 0xc8, 0x4b, 0xff];
    const B: &[u8] = &[0x01, 0x9e, 0x42, 0xf2, 0x16, 0xff];

    fn sets() -> AvcParameterSets {
        let mut sets = AvcParameterSets::default();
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
                assert_eq!(
                    ids(&picture.slices[0].lists),
                    [vec![Some(7)], vec![Some(11)]]
                );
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
        assert_eq!(ids(&p.slices[0].lists)[0], [Some(4)]);
    }

    fn retained_frame(id: u32, slot: ReferenceSlot) -> RetainedReference {
        RetainedReference {
            id,
            slot,
            only_field: None,
        }
    }

    #[test]
    fn reset_changes_the_pair_number_but_not_the_slice_boundary() {
        let (mut first, _) = fixture();
        first.idr_pic_id = None;
        first.frame_num = 7;
        first.field_pic_flag = Some(true);
        first.bottom_field_flag = Some(true);
        first.marking = RefMarking::Adaptive(vec![Mmco::Reset]);
        let mut other = first.clone();
        assert!(first.same_picture(&other));
        other.frame_num = 0;
        assert!(!first.same_picture(&other));
        other.bottom_field_flag = Some(false);
        assert!(!first.complementary_field(&other)); // second field cannot reset
        other.marking = RefMarking::Sliding;
        assert!(first.complementary_field(&other));
        other.frame_num = first.frame_num;
        assert!(!first.complementary_field(&other));
    }

    fn field_fixture() -> (SliceHeader, Sps) {
        let bytes = Bytes::from_static(include_bytes!("../tests/fixtures/paff-forget-top-tff.264"));
        let mut nals =
            wire_codec::nalu::find_annexb_nalu_ranges(&bytes).map(|(_, range)| bytes.slice(range));
        let mut sets = AvcParameterSets::default();
        for nal in nals.by_ref().take(2) {
            assert!(sets.observe_bytes(nal));
        }
        let (h, sps) = sets.parse_slice(&nals.next().unwrap()).unwrap();
        (h, sps.clone())
    }

    #[test]
    fn a_failed_second_assignment_cannot_publish_the_first_field() {
        let (mut first, sps) = field_fixture();
        first.marking = RefMarking::Idr { long_term: true };
        let mut second = first.clone();
        second.idr_pic_id = None;
        second.bottom_field_flag = Some(true);
        second.pic_order_cnt_lsb = Some(1);
        second.marking = RefMarking::Adaptive(vec![Mmco::ForgetLong(0)]);
        let mut tracker = PictureTracker::default();
        assert!(
            tracker
                .push(0, [Ok((first.clone(), &sps)), Ok((second.clone(), &sps))])
                .is_err()
        );
        assert!(tracker.retained_references().next().is_none());
        second.marking = RefMarking::Adaptive(vec![Mmco::MarkLong(0)]);
        tracker
            .push(1, [Ok((first, &sps)), Ok((second, &sps))])
            .unwrap();
        assert_eq!(
            tracker.retained_references().collect::<Vec<_>>(),
            [RetainedReference {
                id: 1,
                slot: ReferenceSlot::Long(0),
                only_field: None
            }]
        );
    }

    #[test]
    fn first_field_reset_on_wrap_can_be_followed_by_its_own_release() {
        use Mmco::{ForgetShort, Reset};
        use RefMarking::{Adaptive, Sliding};
        for (kind, original, bottom) in [(0, 32, -1), (1, 48, 1), (2, 32, 0)] {
            let (mut h, mut s) = field_fixture();
            s.pic_order_cnt_type = kind;
            s.pic_order_cnt_type_1 = (kind == 1).then(cycle);
            s.log2_max_pic_order_cnt_lsb_minus4 = (kind == 0).then_some(2);
            let mut tracker = PictureTracker::default();
            h.field_pic_flag = Some(false);
            h.bottom_field_flag = None;
            for n in 0u16..16 {
                h.frame_num = n;
                h.pic_order_cnt_lsb = (kind == 0).then_some(2 * n);
                tracker.push(u32::from(n), [Ok((h.clone(), &s))]).unwrap();
                h.idr_pic_id = None;
                h.marking = Sliding;
            }
            h.frame_num = 0;
            h.field_pic_flag = Some(true);
            h.bottom_field_flag = Some(false);
            h.pic_order_cnt_lsb = (kind == 0).then_some(32);
            h.marking = Adaptive(vec![Reset]);
            let mut second = h.clone();
            second.bottom_field_flag = Some(true);
            second.pic_order_cnt_lsb = (kind == 0).then_some(63);
            second.marking = Adaptive(vec![ForgetShort(1)]);
            let reset = tracker
                .push(16, [Ok((h.clone(), &s)), Ok((second, &s))])
                .unwrap();
            assert_eq!(reset.prediction_fields, [original, bottom]);
            assert_eq!(reset.poc, bottom.min(0));
            assert_eq!(
                tracker.retained_references().collect::<Vec<_>>(),
                [RetainedReference {
                    id: 16,
                    slot: ReferenceSlot::Short(0),
                    only_field: Some(Parity::Bottom),
                }]
            );
            h.frame_num = 1;
            h.field_pic_flag = Some(false);
            h.bottom_field_flag = None;
            h.pic_order_cnt_lsb = (kind == 0).then_some(2);
            h.marking = Sliding;
            assert_eq!(tracker.push(17, [Ok((h, &s))]).unwrap().poc, 2);
        }
    }

    #[test]
    fn wrap_cannot_reuse_the_number_of_a_retained_field() {
        use Mmco::ForgetShort;
        use RefMarking::{Adaptive, Sliding};
        let (mut h, mut s) = field_fixture();
        s.max_num_ref_frames = 2;
        s.pic_order_cnt_type = 2;
        s.log2_max_pic_order_cnt_lsb_minus4 = None;
        h.pic_order_cnt_lsb = None;
        h.field_pic_flag = Some(false);
        h.bottom_field_flag = None;
        let mut tracker = PictureTracker::default();
        tracker.push(10, [Ok((h.clone(), &s))]).unwrap();
        h.idr_pic_id = None;
        h.slice_type = SliceType::P;
        h.active_refs = [1, 0];
        h.frame_num = 1;
        h.field_pic_flag = Some(true);
        h.bottom_field_flag = Some(false);
        h.marking = Adaptive(vec![ForgetShort(2)]);
        let mut second = h.clone();
        second.bottom_field_flag = Some(true);
        second.marking = Sliding;
        tracker
            .push(11, [Ok((h.clone(), &s)), Ok((second.clone(), &s))])
            .unwrap();
        let mut frame = h.clone();
        frame.field_pic_flag = Some(false);
        frame.bottom_field_flag = None;
        frame.marking = Adaptive(vec![ForgetShort(1)]);
        for n in 2..16 {
            frame.frame_num = n;
            tracker
                .push(10 + u32::from(n), [Ok((frame.clone(), &s))])
                .unwrap();
        }
        assert!(
            tracker
                .retained_references()
                .any(|r| r.id == 10 && r.only_field == Some(Parity::Bottom))
        );
        h.frame_num = 0;
        h.marking = Adaptive(vec![ForgetShort(1)]);
        second.frame_num = 0;
        assert!(
            tracker
                .clone()
                .push(26, [Ok((h, &s)), Ok((second, &s))])
                .is_err()
        );
        frame.frame_num = 0;
        frame.nal_ref_idc = 0;
        frame.marking = RefMarking::None;
        assert!(tracker.push(26, [Ok((frame, &s))]).is_err());
        assert!(tracker.retained_references().next().is_none());
    }

    #[test]
    fn duplicate_identity_cannot_merge_unrelated_reference_fields() {
        let (mut h, mut sps) = fixture();
        sps.max_num_ref_frames = 2;
        let mut tracker = PictureTracker::default();
        tracker.push(10, [Ok((h.clone(), &sps))]).unwrap();
        h.idr_pic_id = None;
        h.frame_num = 1;
        h.pic_order_cnt_lsb = Some(2);
        h.marking = RefMarking::Sliding;
        assert!(tracker.push(10, [Ok((h, &sps))]).is_err());
        assert!(tracker.retained_references().next().is_none());
    }

    #[test]
    fn retained_references_report_a_promotion_after_list_construction() {
        let (mut h, mut sps) = fixture();
        sps.max_num_ref_frames = 3;
        let mut tracker = PictureTracker::default();
        tracker.push(10, [Ok((h.clone(), &sps))]).unwrap();
        assert_eq!(
            tracker.retained_references().collect::<Vec<_>>(),
            [retained_frame(10, ReferenceSlot::Short(0))]
        );
        h.idr_pic_id = None;
        h.frame_num = 1;
        h.slice_type = SliceType::P;
        h.active_refs = [1, 0];
        h.pic_order_cnt_lsb = Some(2);
        h.marking = RefMarking::Adaptive(vec![
            Mmco::SetMaxLongPlusOne(3),
            Mmco::AssignLong {
                difference: 1,
                index: 1,
            },
        ]);
        let picture = tracker.push(11, [Ok((h, &sps))]).unwrap();
        assert_eq!(ids(&picture.slices[0].lists)[0], [Some(10)]);
        let mut retained = tracker.retained_references().collect::<Vec<_>>();
        retained.sort_unstable_by_key(|r| r.id);
        assert_eq!(
            retained,
            [
                retained_frame(10, ReferenceSlot::Long(1)),
                retained_frame(11, ReferenceSlot::Short(1))
            ]
        );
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
            assert_eq!(order.next(&h, &s).unwrap().frames(), (expected, expected));
        }
        h.marking = RefMarking::Adaptive(vec![Mmco::Reset]);
        h.frame_num = 5;
        h.delta_pic_order_cnt_bottom = -2;
        h.pic_order_cnt_lsb = Some(10);
        assert!(order.clone().next(&h, &s).is_err());
        h.pic_order_cnt_lsb = Some(12);
        let counts = order.next(&h, &s).unwrap();
        assert_eq!(counts.fields, [28, 26]);
        assert_eq!(counts.frames(), (26, 0));
        h.pic_order_cnt_lsb = Some(10);
        h.frame_num = 1;
        h.marking = RefMarking::Sliding;
        h.delta_pic_order_cnt_bottom = 0;
        assert_eq!(order.next(&h, &s).unwrap().frames(), (10, 10));
    }

    #[test]
    fn invalid_idr_order_and_non_reference_duplicate_frame_num_are_rejected() {
        let (mut h, s) = fixture();
        h.pic_order_cnt_lsb = Some(1);
        let mut order = OrderState::default();
        assert!(order.clone().next(&h, &s).is_err());
        h.delta_pic_order_cnt_bottom = -1;
        assert_eq!(order.next(&h, &s).unwrap().frames(), (0, 0));
        h.nal_ref_idc = 0;
        h.idr_pic_id = None;
        assert!(order.next(&h, &s).is_err());
    }

    fn cycle() -> PicOrderCntType1 {
        let mut w = MsbBitWriter::new();
        w.write_bit(false);
        w.write_se(-1).unwrap();
        w.write_se(1).unwrap();
        w.write_ue(2).unwrap();
        w.write_se(2).unwrap();
        w.write_se(4).unwrap();
        w.write_rbsp_trailing_bits();
        PicOrderCntType1::decode_bits_cursor(&mut RbspBitReader::new(&w.into_ebsp_bytes())).unwrap()
    }

    #[test]
    fn a_gap_before_a_non_reference_picture_advances_once_and_keeps_list_indices() {
        use Mmco::{AssignLong, ForgetShort, SetMaxLongPlusOne};
        for kind in 0..=2 {
            let (mut h, mut s) = fixture();
            s.gaps_in_frame_num_value_allowed_flag = true;
            s.max_num_ref_frames = 3;
            s.pic_order_cnt_type = kind;
            if kind == 1 {
                s.pic_order_cnt_type_1 = Some(cycle());
            }
            let mut tracker = PictureTracker::default();
            let id = u32::MAX;
            tracker.push(id, [Ok((h.clone(), &s))]).unwrap();
            h.idr_pic_id = None;
            h.frame_num = 2;
            h.nal_ref_idc = 0;
            h.slice_type = SliceType::B;
            h.active_refs = [2, 2];
            h.marking = RefMarking::None;
            h.pic_order_cnt_lsb = Some(1);
            let b = tracker.push(20, [Ok((h.clone(), &s))]).unwrap();
            let present = vec![Some(id), None];
            let gap = vec![None, Some(id)];
            let expected = match kind {
                0 => [present.clone(), present],
                1 => [present, gap],
                _ => [gap, present],
            };
            assert_eq!(ids(&b.slices[0].lists), expected);
            assert_eq!(
                tracker.retained_references().collect::<Vec<_>>(),
                [retained_frame(id, ReferenceSlot::Short(0))]
            );

            h.nal_ref_idc = 1;
            h.slice_type = SliceType::P;
            h.active_refs = [2, 0];
            h.pic_order_cnt_lsb = Some(4);
            // MMCO 3 cannot promote an inferred frame, but MMCO 1 may remove it.
            h.marking = RefMarking::Adaptive(vec![
                SetMaxLongPlusOne(1),
                AssignLong {
                    difference: 1,
                    index: 0,
                },
            ]);
            assert!(tracker.clone().push(21, [Ok((h.clone(), &s))]).is_err());
            h.marking = RefMarking::Adaptive(vec![ForgetShort(1)]);
            let p = tracker.push(21, [Ok((h, &s))]).unwrap();
            assert_eq!(ids(&p.slices[0].lists)[0], [None, Some(id)]);
            assert_eq!(tracker.retained_references().count(), 2);
        }
    }

    #[test]
    fn reset_compares_poc_against_inferred_frames_using_zero_deltas() {
        let (mut h, mut s) = fixture();
        s.gaps_in_frame_num_value_allowed_flag = true;
        s.pic_order_cnt_type = 1;
        s.pic_order_cnt_type_1 = Some(cycle());
        s.max_num_ref_frames = 1;
        let mut tracker = PictureTracker::default();
        tracker.push(1, [Ok((h.clone(), &s))]).unwrap();
        h.idr_pic_id = None;
        h.frame_num = 4;
        h.marking = RefMarking::Adaptive(vec![Mmco::Reset]);
        // §8.2.1 includes inferred POCs 2, 6 and 8 in listD. A reset at
        // 4 would precede earlier pictures, even though only 0 was coded.
        h.delta_pic_order_cnt = [-8, 0];
        assert!(tracker.clone().push(2, [Ok((h.clone(), &s))]).is_err());
        h.delta_pic_order_cnt = [0; 2];
        let picture = tracker.push(2, [Ok((h, &s))]).unwrap();
        assert_eq!((picture.prediction_poc, picture.poc), (12, 0));
    }

    #[test]
    fn long_gaps_keep_the_short_term_window_across_wrap_and_preserve_long_term() {
        let (mut h, mut s) = fixture();
        s.gaps_in_frame_num_value_allowed_flag = true;
        s.log2_max_frame_num_minus4 = 12;
        s.max_num_ref_frames = 4;
        s.pic_order_cnt_type = 1;
        s.pic_order_cnt_type_1 = Some(cycle());
        h.marking = RefMarking::Idr { long_term: true };
        let mut tracker = PictureTracker::default();
        tracker.push(10, [Ok((h.clone(), &s))]).unwrap();
        h.idr_pic_id = None;
        h.frame_num = 65_534;
        h.slice_type = SliceType::P;
        h.active_refs = [4, 0];
        h.marking = RefMarking::Sliding;
        let p = tracker.push(20, [Ok((h.clone(), &s))]).unwrap();
        assert_eq!(p.poc, 196_602);
        assert_eq!(ids(&p.slices[0].lists)[0], [None, None, None, Some(10)]);
        // A gap may not pass over an already retained short-term number.
        h.frame_num = 65_533;
        assert!(tracker.clone().push(30, [Ok((h.clone(), &s))]).is_err());
        h.frame_num = 1;
        let p = tracker.push(30, [Ok((h, &s))]).unwrap();
        assert_eq!(p.poc, 196_610);
        assert_eq!(ids(&p.slices[0].lists)[0], [None, None, Some(20), Some(10)]);
        let mut retained = tracker.retained_references().collect::<Vec<_>>();
        retained.sort_unstable_by_key(|r| r.id);
        assert_eq!(
            retained,
            [
                retained_frame(10, ReferenceSlot::Long(0)),
                retained_frame(30, ReferenceSlot::Short(1))
            ]
        );
    }

    #[test]
    fn type_one_cycles_non_reference_deltas_and_field_minimum() {
        let (mut h, mut s) = fixture();
        s.pic_order_cnt_type = 1;
        s.pic_order_cnt_type_1 = Some(cycle());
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
            assert_eq!(order.next(&h, &s).unwrap().frames(), (poc, poc));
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
                assert_eq!(order.next(&h, &s).unwrap().frames().0, expected - 1);
                assert!(order.next(&h, &s).is_err());
            }
            h.nal_ref_idc = 1;
            assert_eq!(order.next(&h, &s).unwrap().frames().0, expected);
        }
    }
}
