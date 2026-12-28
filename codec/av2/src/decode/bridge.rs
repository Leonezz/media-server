//! Reference identities and raw hashes for the assembler's live slots.
//! The backend owns the ungrained reference planes, including the complete
//! §7.23 MI grid. Only an externally returned picture can extend their life.

use std::sync::{Arc, Weak};

use super::{
    Av2ChromaFormat, Av2CodedFrame, DecodeError, OutputMode, Picture, PixelLayout, Samples,
    hash::FrameHashes,
};
use crate::frame::{NUM_REF_FRAMES, OutputTransition};

#[derive(Default)]
pub(super) struct References {
    slots: [Option<Slot>; NUM_REF_FRAMES],
}

#[derive(Clone)]
enum Slot {
    Producer(Weak<rav2d::FrameHeader>),
    Hashes(Arc<FrameHashes>),
}

#[expect(
    clippy::large_enum_variant,
    reason = "keep the normal backend picture inline"
)]
pub(super) enum Reconstruction {
    Backend(rav2d::Picture),
    Bridge(Arc<rav2d::Picture>),
}

impl Reconstruction {
    fn picture(&self) -> &rav2d::Picture {
        match self {
            Self::Backend(raw) => raw,
            Self::Bridge(raw) => raw,
        }
    }

    pub(super) fn bit_depth(&self) -> u8 {
        self.picture().p.bpc as u8
    }

    pub(super) fn row_u8(&self, c: usize, y: usize) -> Option<&[u8]> {
        self.picture().plane_row_u8(c, y)
    }

    pub(super) fn row_u16(&self, c: usize, y: usize) -> Option<&[u16]> {
        self.picture().plane_row_u16(c, y)
    }
}

impl References {
    // Apply §7.4.4 releases even on SEF so a stale identity cannot be
    // used after the reference becomes unavailable.
    pub(super) fn prepare(&mut self, transition: OutputTransition) {
        for (i, position) in self.slots.iter_mut().enumerate() {
            if transition.available & (1 << i) == 0 {
                *position = None;
            }
        }
    }

    fn commit(&mut self, transition: OutputTransition, mut refresh: u16, value: Option<Slot>) {
        while refresh != 0 {
            let i = refresh.trailing_zeros() as usize;
            self.slots[i] = if transition.stored & (1 << i) != 0 {
                value.clone()
            } else {
                None
            };
            refresh &= refresh - 1;
        }
    }

    // These producers cannot source a bridge. A later show-existing
    // instruction can carry the first declaration for this slot.
    pub(super) fn observe_hashes(
        &mut self,
        frame: &Av2CodedFrame,
        hashes: FrameHashes,
    ) -> Result<(), DecodeError> {
        let transition = frame
            .output_transition
            .ok_or(DecodeError::MissingReference)?;
        let mask = frame
            .info()
            .refresh_mask()
            .ok_or(DecodeError::MissingReference)?;
        let value = (transition.stored != 0).then(|| Slot::Hashes(Arc::new(hashes)));
        self.commit(transition, mask, value);
        Ok(())
    }

    pub(super) fn hashes(&self, slot: u8) -> Result<&FrameHashes, DecodeError> {
        match self.slots.get(usize::from(slot)).and_then(Option::as_ref) {
            Some(Slot::Hashes(hashes)) => Ok(hashes),
            _ => Err(DecodeError::MissingReference),
        }
    }

    pub(super) fn observe(
        &mut self,
        frame: &Av2CodedFrame,
        raw: &rav2d::Picture,
    ) -> Result<(), DecodeError> {
        let transition = frame
            .output_transition
            .ok_or(DecodeError::MissingReference)?;
        let mask = frame
            .info()
            .refresh_mask()
            .ok_or(DecodeError::MissingReference)?;
        let header = raw
            .frame_hdr
            .as_ref()
            .ok_or(DecodeError::InconsistentPicture)?;
        self.commit(
            transition,
            mask,
            Some(Slot::Producer(Arc::downgrade(header))),
        );
        Ok(())
    }

    pub(super) fn reconstruct(
        &mut self,
        decoder: &mut rav2d::Decoder,
        frame: &Av2CodedFrame,
        slot: u8,
        mode: OutputMode,
        motion: Option<super::global_motion::Prepared<'_>>,
    ) -> Result<Picture, DecodeError> {
        let info = frame.info();
        let config = frame.config();
        let seq = config.syntax();
        let transition = frame
            .output_transition
            .ok_or(DecodeError::MissingReference)?;
        let source = transition
            .bridge_source
            .ok_or(DecodeError::MissingReference)?;
        let size = info
            .coded_size(seq, None)
            .ok_or(DecodeError::MissingReference)?;
        let mask = info.refresh_mask().ok_or(DecodeError::MissingReference)?;
        let crop = config
            .visible_rect(size.0, size.1)
            .map_err(|_| DecodeError::InconsistentPicture)?;
        let Some(Slot::Producer(weak)) = &self.slots[usize::from(slot)] else {
            return Err(DecodeError::MissingReference);
        };
        let original = weak.upgrade().ok_or(DecodeError::MissingReference)?;
        if frame.display_size() != Some((crop.2, crop.3))
            || (original.width as u32, original.height as u32) != source.size
            || Some(original.display_order_hint) != info.display_order_hint()
            || original.xlayer_id != frame.header().xlayer_id()
            || mask == 0
            || transition.stored != mask
        {
            return Err(DecodeError::InconsistentPicture);
        }

        let raw =
            decoder.reconstruct_bridge(slot, &original, size, mask, frame.header().tlayer_id())?;
        let header = raw
            .frame_hdr
            .as_ref()
            .ok_or(DecodeError::InconsistentPicture)?;
        let layout = match seq.prefix.chroma_format_idc {
            Av2ChromaFormat::Monochrome => PixelLayout::I400,
            Av2ChromaFormat::Yuv420 => PixelLayout::I420,
            _ => return Err(DecodeError::InconsistentPicture),
        };
        if (raw.p.w as u32, raw.p.h as u32) != size
            || raw.p.layout != layout
            || raw.p.bpc != i32::from(seq.prefix.bit_depth())
            || header.frame_offset != original.frame_offset
            || header.display_order_hint != original.display_order_hint
            || header.tlayer_id != frame.header().tlayer_id()
            || header.n_ref_frames != 1
            || header.refidx[0] != slot as i8
            || header.refresh_frame_flags != mask
            || info.base_q_idx() != Some(header.quant.yac)
            || info.delta_q_uv_ac() != Some([header.quant.uac_delta, header.quant.vac_delta])
        {
            return Err(DecodeError::InconsistentPicture);
        }
        if let Some(prepared) = motion {
            prepared.verify(&raw)?;
        }
        self.observe(frame, &raw)?;
        Ok(Picture {
            samples: Samples::Original(Reconstruction::Bridge(raw), mode),
            crop,
            chroma: seq.prefix.chroma_format_idc,
            order_hint: info.order_hint,
            check_redisplay_hashes: false,
        })
    }
}
