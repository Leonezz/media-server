//! SEI-only steps of H.266 Annex C. The owner of the access unit decides
//! which layers and VCL units actually survived the preceding steps.

use std::borrow::Cow;

use wire_codec::{
    WireCodecError, WireCodecResult,
    ebsp::{rbsp_vec_to_ebsp_bytes, unescape_ebsp_to_rbsp},
};

use super::{
    VvcScalableNesting, VvcSeiMessages, VvcSeiPayload,
    nesting::{MAX_LAYER_ID, MAX_OLSS, SCALABLE_NESTING, Timing, check_layer},
};
use crate::{SeiData, SeiError, SeiMode, SeiRemainder, check_ebsp_len, payload, read_sei};

#[derive(Clone, Copy)]
struct Target<'a> {
    nal_layer_id: u8,
    ols: usize,
    layers: &'a [u8],
    same_pic_timing: bool,
}

#[derive(Clone, Copy)]
enum Selection<'a> {
    // C.6 step 8 always applies. Step 9 depends on the input VCL layer set.
    Ols { removes_layers: bool },
    // C.7 steps 4, 6 and 7 after step 2 has removed VCL units.
    Subpictures(&'a [u16]),
}

/// A reduced SEI NAL retains the original RBSP coordinates of the
/// nested messages. Emulation prevention is applied *after* promotion,
/// so the number of escape bytes at a join does not affect this map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VvcSeiOrigins {
    // (exclusive end in the new RBSP, original start - new start).
    // One entry per selected nesting wrapper, not per payload byte.
    runs: Box<[(u32, u32)]>,
}

impl VvcSeiOrigins {
    /// Translate a promoted SEI payload offset, including a zero-length
    /// payload at the end of a wrapper.
    pub fn original_payload_start(&self, offset: u32) -> Option<u32> {
        // A payload may start exactly at the next run. Its last size byte
        // always belongs to the same promoted message, even when empty.
        self.original_byte(offset.checked_sub(1)?)?.checked_add(1)
    }

    /// Translate a promoted byte, excluding the regenerated trailing bits.
    pub fn original_byte(&self, byte: u32) -> Option<u32> {
        let i = self.runs.partition_point(|&(end, _)| end <= byte);
        byte.checked_add(self.runs.get(i)?.1)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VvcSeiProjection<'a> {
    Original(&'a [u8]),
    Promoted {
        ebsp: Vec<u8>,
        origins: VvcSeiOrigins,
    },
}

impl AsRef<[u8]> for VvcSeiProjection<'_> {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Original(bytes) => bytes,
            Self::Promoted { ebsp, .. } => ebsp,
        }
    }
}

impl VvcSeiMessages {
    /// H.266 V4 C.6 steps 8 and 9 for an SEI NAL that survived steps 2–7.
    /// `ebsp` is the same NAL body passed to VvcSei::read, excluding its header.
    /// `target_layers` contains nuh_layer_id values from LayerIdInOls.
    /// `removes_layers` means at least one input VCL layer is not in that list.
    ///
    /// None removes the NAL. A borrowed body keeps it unchanged. An owned
    /// body replaces the original body under the same prefix/suffix NAL header.
    pub fn extract_ols<'a>(
        &self,
        ebsp: &'a [u8],
        nal_layer_id: u8,
        target_ols_idx: usize,
        target_layers: &[u8],
        removes_layers: bool,
        same_pic_timing_in_all_ols: bool,
    ) -> Result<Option<VvcSeiProjection<'a>>, SeiError> {
        let target = Target {
            nal_layer_id,
            ols: target_ols_idx,
            layers: target_layers,
            same_pic_timing: same_pic_timing_in_all_ols,
        };
        self.extract(ebsp, target, Selection::Ols { removes_layers })
    }

    /// H.266 V4 C.7 steps 4, 6 and 7 after removal of one or more VCL
    /// NAL units by step 2. Supply SubpicIdVal for each multi-subpicture layer
    /// of the target OLS. Single-subpicture layers require no additional ID.
    pub fn extract_subpictures<'a>(
        &self,
        ebsp: &'a [u8],
        nal_layer_id: u8,
        target_ols_idx: usize,
        target_layers: &[u8],
        subpicture_ids: &[u16],
        same_pic_timing_in_all_ols: bool,
    ) -> Result<Option<VvcSeiProjection<'a>>, SeiError> {
        if subpicture_ids.len() > target_layers.len() {
            return Err(WireCodecError::InvalidData("too many selected VVC subpictures").into());
        }
        let target = Target {
            nal_layer_id,
            ols: target_ols_idx,
            layers: target_layers,
            same_pic_timing: same_pic_timing_in_all_ols,
        };
        self.extract(ebsp, target, Selection::Subpictures(subpicture_ids))
    }

    fn extract<'a>(
        &self,
        ebsp: &'a [u8],
        target: Target<'_>,
        selection: Selection<'_>,
    ) -> Result<Option<VvcSeiProjection<'a>>, SeiError> {
        check_ebsp_len(ebsp.len()).map_err(SeiError::Limit)?;
        check_layer(target.nal_layer_id)?;
        if target.ols >= MAX_OLSS
            || target.layers.is_empty()
            || target.layers.len() > usize::from(MAX_LAYER_ID) + 1
            || target.layers.iter().any(|&id| id > MAX_LAYER_ID)
        {
            return Err(WireCodecError::InvalidData("invalid VVC SEI extraction target").into());
        }
        self.validate_composition(target.same_pic_timing)?;
        let mut output = Messages::new(ebsp);
        let mut promoted_timing = Timing::default();
        let mut remove = false;
        let mut select = |sn: &VvcScalableNesting| -> WireCodecResult<()> {
            if sn
                .additional_layer_ids()
                .is_some_and(|ids| ids.iter().any(|&layer| layer <= target.nal_layer_id))
            {
                return Err(WireCodecError::InvalidData(
                    "nesting layer is not above nuh_layer_id",
                ));
            }
            let applies = sn.applies_to_ols(target.ols);
            let layer_match =
                matches!(target.layers, [id] if sn.applies_to_layer(target.nal_layer_id, *id));
            let promote = match selection {
                Selection::Ols { removes_layers } => {
                    // Step 8 removes the whole NAL, even if another wrapper matches.
                    remove |= sn.ols_indices().is_some() && !applies;
                    removes_layers && sn.subpicture_ids().is_none()
                }
                Selection::Subpictures(ids) => {
                    // C.7.4 removes a NAL with no matching ID. Step 6 removes
                    // whole-picture targets. Step 7c lifts only a full match.
                    remove |= sn.subpicture_ids().is_none()
                        || !ids.iter().any(|&id| sn.applies_to_subpicture(Some(id)));
                    ids.iter().all(|&id| sn.applies_to_subpicture(Some(id)))
                }
            };
            if !remove && promote && (applies || layer_match) {
                if !promoted_timing.can_precede(sn.nested.timing_codes()) {
                    return Err(WireCodecError::InvalidData(
                        "out-of-order timing between scalable nesting messages",
                    ));
                }
                promoted_timing.merge(sn.nested.timing_codes());
                output.append(sn)?;
            }
            Ok(())
        };
        self.visit_nesting(ebsp, target.nal_layer_id, &mut select)?;
        let reduce = !matches!(
            selection,
            Selection::Ols {
                removes_layers: false
            }
        );
        if remove
            || (reduce
                && self
                    .timing_codes()
                    .remove_on_reduction(target.same_pic_timing))
            || (matches!(selection, Selection::Subpictures(_)) && self.direct_hash)
        {
            return Ok(None);
        }
        output.finish().map(Some)
    }

    fn visit_nesting(
        &self,
        ebsp: &[u8],
        nal_layer_id: u8,
        mut visit: impl FnMut(&VvcScalableNesting) -> WireCodecResult<()>,
    ) -> Result<(), SeiError> {
        for (index, message) in self.messages.iter().enumerate() {
            if message.header.kind == SCALABLE_NESTING {
                let result = match &message.data {
                    SeiData::Codec(VvcSeiPayload::ScalableNesting(sn)) => visit(sn),
                    _ => Err(WireCodecError::InvalidData(
                        "invalid scalable nesting selector",
                    )),
                };
                result.map_err(|source| SeiError::Message {
                    index: index as u32,
                    kind: SCALABLE_NESTING,
                    source,
                })?;
            }
        }
        let Some(placement) = self.omitted_nesting else {
            return Ok(());
        };
        // Only a NAL with an omitted wrapper needs replay. Interpret one
        // wrapper at a time using the very same bounded cursor and grammar.
        wire_codec::decode_rbsp(ebsp, |c| {
            let mut cancelled = || false;
            let mut index = 0;
            read_sei(c, ebsp, &[], SeiMode::Visit(&mut cancelled), |c, header| {
                let omitted = index >= self.messages.len();
                index += 1;
                payload(c, header, false, |c, header| {
                    if !omitted || header.kind != SCALABLE_NESTING {
                        return Ok(SeiRemainder::Opaque);
                    }
                    let sn = VvcScalableNesting::decode(c, placement, Some(nal_layer_id), None)?;
                    visit(&sn)?;
                    Ok(SeiRemainder::Extension)
                })
            })
        })
    }
}

// Copy only complete child sei_message() records. Header octets, unknown
// payloads and extension bits survive unchanged in the logical byte domain.
// Escaping must run once across all newly adjacent child records.
struct Messages<'a> {
    ebsp: &'a [u8],
    rbsp: Option<Cow<'a, [u8]>>,
    selected: Vec<u8>,
    runs: Vec<(u32, u32)>,
    last_end: usize,
}

impl<'a> Messages<'a> {
    fn new(ebsp: &'a [u8]) -> Self {
        Self {
            ebsp,
            rbsp: None,
            selected: Vec::new(),
            runs: Vec::new(),
            last_end: 0,
        }
    }

    fn append(&mut self, sn: &VvcScalableNesting) -> WireCodecResult<()> {
        let source = self
            .rbsp
            .get_or_insert_with(|| unescape_ebsp_to_rbsp(self.ebsp));
        let range = sn.record_range();
        if range.is_empty() || range.start < self.last_end || range.end >= source.len() {
            return Err(WireCodecError::InvalidData(
                "nested SEI range outside original RBSP",
            ));
        }
        // check_ebsp_len and non-overlapping ranges bound the
        // concatenated length and this non-negative shift.
        let shift = range.start - self.selected.len();
        self.last_end = range.end;
        self.selected.extend_from_slice(&source[range]);
        self.runs.push((self.selected.len() as u32, shift as u32));
        Ok(())
    }

    fn finish(mut self) -> Result<VvcSeiProjection<'a>, SeiError> {
        if self.selected.is_empty() {
            return Ok(VvcSeiProjection::Original(self.ebsp));
        }
        // All messages are byte-aligned. No wrapper extension belongs here.
        const RBSP_TRAILING_BITS: u8 = 0x80;
        self.selected.push(RBSP_TRAILING_BITS);
        let escaped = rbsp_vec_to_ebsp_bytes(self.selected);
        check_ebsp_len(escaped.len()).map_err(SeiError::Limit)?;
        Ok(VvcSeiProjection::Promoted {
            ebsp: escaped.into(),
            origins: VvcSeiOrigins {
                runs: self.runs.into_boxed_slice(),
            },
        })
    }
}
