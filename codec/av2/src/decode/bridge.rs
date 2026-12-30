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
struct Slot {
    producer: Weak<rav2d::FrameHeader>,
    hashes: Option<Arc<FrameHashes>>,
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
    // Apply §7.4.4 releases even on SEF. A switch may have restricted
    // a live picture for output while its samples still serve prediction.
    pub(super) fn prepare(&mut self, transition: OutputTransition) {
        for (i, position) in self.slots.iter_mut().enumerate() {
            if transition.occupied & (1 << i) == 0 {
                *position = None;
            }
        }
    }

    pub(super) fn hashes(&self, slot: u8) -> Result<&FrameHashes, DecodeError> {
        self.slots
            .get(usize::from(slot))
            .and_then(Option::as_ref)
            .and_then(|s| s.hashes.as_deref())
            .ok_or(DecodeError::MissingReference)
    }

    // A later show-existing instruction can carry the first declaration.
    // Verify the reconstruction before publishing either its identity or hashes.
    pub(super) fn observe(
        &mut self,
        frame: &Av2CodedFrame,
        raw: Reconstruction,
        crop: (u32, u32, u32, u32),
        mode: OutputMode,
    ) -> Result<Picture, DecodeError> {
        let transition = frame
            .output_transition
            .ok_or(DecodeError::MissingReference)?;
        let mut refresh = frame
            .info()
            .refresh_mask()
            .ok_or(DecodeError::MissingReference)?;
        let header = raw
            .picture()
            .frame_hdr
            .as_ref()
            .ok_or(DecodeError::InconsistentPicture)?;
        let producer = Arc::downgrade(header);
        let expected = super::chroma::raw_hashes(frame)?;
        let picture = Picture {
            samples: Samples::Original(raw, mode),
            crop,
            chroma: frame.config().syntax().prefix.chroma_format_idc,
            order_hint: frame.info().order_hint,
            check_redisplay_hashes: expected.is_some(),
        };
        let hashes = if let Some(expected) = expected {
            let actual = picture
                .frame_hashes(&mut || false)?
                .ok_or(DecodeError::InconsistentPicture)?;
            expected.verify(&actual)?;
            (transition.stored != 0).then(|| Arc::new(actual))
        } else {
            None
        };
        let value = Slot { producer, hashes };
        while refresh != 0 {
            let i = refresh.trailing_zeros() as usize;
            self.slots[i] = (transition.stored & (1 << i) != 0).then(|| value.clone());
            refresh &= refresh - 1;
        }
        Ok(picture)
    }

    pub(super) fn reconstruct(
        &mut self,
        decoder: &mut rav2d::Decoder,
        frame: &Av2CodedFrame,
        slot: u8,
        first_in_tu: bool,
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
        // §§7.3.2, 7.4.6. Both slot tables belong to this logical stream.
        // The backend verifies the exact producer by identity, even if
        // an intervening MSDO reassigned its original extended-layer ID.
        let original = self.slots[usize::from(slot)]
            .as_ref()
            .and_then(|s| s.producer.upgrade())
            .ok_or(DecodeError::MissingReference)?;
        if frame.display_size() != Some((crop.2, crop.3))
            || (original.width as u32, original.height as u32) != source.size
            || (info.restricted_references == 0
                && Some(original.display_order_hint) != info.display_order_hint())
            || mask == 0
            || transition.stored != mask
        {
            return Err(DecodeError::InconsistentPicture);
        }

        let h = frame.header();
        let layers = (h.tlayer_id(), h.mlayer_id(), h.xlayer_id());
        let raw = decoder.reconstruct_bridge(slot, &original, size, mask, layers, first_in_tu)?;
        let header = raw
            .frame_hdr
            .as_ref()
            .ok_or(DecodeError::InconsistentPicture)?;
        let layout = match seq.prefix.chroma_format_idc {
            Av2ChromaFormat::Monochrome => PixelLayout::I400,
            Av2ChromaFormat::Yuv420 => PixelLayout::I420,
            Av2ChromaFormat::Yuv422 => PixelLayout::I422,
            Av2ChromaFormat::Yuv444 => PixelLayout::I444,
        };
        if (raw.p.w as u32, raw.p.h as u32) != size
            || raw.p.layout != layout
            || raw.p.bpc != i32::from(seq.prefix.bit_depth())
            || header.frame_offset != original.frame_offset
            || Some(header.display_order_hint) != info.display_order_hint()
            || header.restricted_references != info.restricted_references
            || (header.tlayer_id, header.mlayer_id, header.xlayer_id) != layers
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
        self.observe(frame, Reconstruction::Bridge(raw), crop, mode)
    }
}
