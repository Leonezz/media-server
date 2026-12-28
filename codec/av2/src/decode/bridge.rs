//! §5.18.4.2 and §7.23. The pinned rav2d does not reconstruct bridge
//! pictures. Keep their ungrained references separately, and never submit
//! a dependent coded picture to a backend that still has the old slots.

use std::sync::{Arc, Weak};
use wire_codec::{BitWrite, MsbBitWriter, WireEncode};

use super::{
    Av2ChromaFormat, Av2CodecError, Av2CodedFrame, Av2Obu, Av2ObuType, DecodeError, OutputMode,
    Picture, PixelLayout, Samples, backend_picture, hash::FrameHashes,
};
use crate::{
    frame::{NUM_REF_FRAMES, OutputTransition},
    obu::Av2ObuHeader,
    seq::Av2SequenceHeader,
};

mod prediction;

#[derive(Default)]
pub(super) struct References {
    slots: [Option<Slot>; NUM_REF_FRAMES],
}

#[derive(Clone)]
enum Slot {
    Key(Arc<rav2d::Picture>),
    Native(Weak<rav2d::FrameHeader>),
    Bridge(Arc<Planar>),
    Verified(Arc<FrameHashes>),
}

#[expect(
    clippy::large_enum_variant,
    reason = "keep the normal backend picture inline"
)]
pub(super) enum Reconstruction {
    Backend(rav2d::Picture),
    Key(Arc<rav2d::Picture>),
    Planar(Arc<Planar>),
}

/// Ungrained samples from a bridge or an output-only TIP filter pass.
pub(super) struct Planar {
    pub(super) size: (u32, u32),
    pub(super) chroma: Av2ChromaFormat,
    pub(super) pixels: Pixels,
}

pub(super) enum Pixels {
    Eight([Vec<u8>; 3]),
    Ten([Vec<u16>; 3]),
}

impl Planar {
    // §5.18.4.4. A later bridge can sample the reconstructed part of
    // the final 8x8 region beyond the coded width and height.
    fn row<'a, T>(&self, planes: &'a [Vec<T>; 3], c: usize, y: usize) -> Option<&'a [T]> {
        let stride =
            self.size.0.next_multiple_of(8) as usize >> super::Subsampling::plane(self.chroma, c).x;
        planes.get(c)?.get(y * stride..(y + 1) * stride)
    }
}

impl Reconstruction {
    pub(super) fn bit_depth(&self) -> u8 {
        match self {
            Self::Backend(raw) => raw.p.bpc as u8,
            Self::Key(raw) => raw.p.bpc as u8,
            Self::Planar(raw) => match raw.pixels {
                Pixels::Eight(_) => 8,
                Pixels::Ten(_) => 10,
            },
        }
    }

    pub(super) fn row_u8(&self, c: usize, y: usize) -> Option<&[u8]> {
        match self {
            Self::Backend(raw) => raw.plane_row_u8(c, y),
            Self::Key(raw) => raw.plane_row_u8(c, y),
            Self::Planar(raw) => match &raw.pixels {
                Pixels::Eight(planes) => raw.row(planes, c, y),
                Pixels::Ten(_) => None,
            },
        }
    }

    pub(super) fn row_u16(&self, c: usize, y: usize) -> Option<&[u16]> {
        match self {
            Self::Backend(raw) => raw.plane_row_u16(c, y),
            Self::Key(raw) => raw.plane_row_u16(c, y),
            Self::Planar(raw) => match &raw.pixels {
                Pixels::Ten(planes) => raw.row(planes, c, y),
                Pixels::Eight(_) => None,
            },
        }
    }
}

// The pinned backend keeps FrameType private. Its default variant is Key.
fn is_backend_key(header: &rav2d::FrameHeader) -> bool {
    header.frame_type == Default::default()
}

// Ask for a copy only when a bridge actually uses a native slot. This
// private SEF never reaches the presentation graph or the original OBUs.
// rav2d reuses the same header Arc for all copies of a producer.
// Check its identity even when size and order hint happen to coincide.
fn read_slot(
    decoder: &mut rav2d::Decoder,
    seq: &Av2SequenceHeader,
    slot: u8,
    size: (u32, u32),
    original: &Weak<rav2d::FrameHeader>,
) -> Result<Reconstruction, DecodeError> {
    let original = original.upgrade().ok_or(DecodeError::MissingReference)?;
    // A key SEF replaces the entire backend reference map. Never issue one.
    if is_backend_key(&original) || original.refresh_frame_flags & (1 << slot) == 0 {
        return Err(DecodeError::InconsistentPicture);
    }
    let mut payload = MsbBitWriter::new();
    for id in [0, seq.prefix.seq_header_id] {
        payload
            .write_uvlc(u32::from(id))
            .map_err(Av2CodecError::from)?;
    }
    let bits = u8::BITS - (seq.reference_slots() - 1).leading_zeros();
    payload
        .write_bits(bits, u64::from(slot))
        .map_err(Av2CodecError::from)?;
    payload.write_bit(true); // implicit order hint
    if seq.film_grain_params_present {
        payload.write_bit(false);
    }
    payload.write_bit(true); // trailing_one_bit
    let request = Av2Obu::try_new(
        Av2ObuHeader::new(Av2ObuType::RegularSef),
        payload.into_bytes(),
    )?;
    let raw = backend_picture(decoder, request.encode_to_vec()?)?;
    let layout = match seq.prefix.chroma_format_idc {
        Av2ChromaFormat::Monochrome => PixelLayout::I400,
        Av2ChromaFormat::Yuv420 => PixelLayout::I420,
        _ => return Err(DecodeError::InconsistentPicture),
    };
    if (raw.p.w as u32, raw.p.h as u32) != size
        || raw.p.bpc != i32::from(seq.prefix.bit_depth())
        || raw.p.layout != layout
        || raw
            .frame_hdr
            .as_ref()
            .is_none_or(|h| !Arc::ptr_eq(h, &original))
    {
        return Err(DecodeError::InconsistentPicture);
    }
    Ok(Reconstruction::Backend(raw))
}

impl References {
    // Apply §7.4.4 releases even on SEF, before allocating the next
    // reconstruction. The sample budget counts the surviving map.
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

    // Checked producers cannot source a bridge. Retain the verified
    // ungrained hashes for later show-existing instructions.
    pub(super) fn observe_verified(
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
        let value = (transition.stored != 0).then(|| Slot::Verified(Arc::new(hashes)));
        self.commit(transition, mask, value);
        Ok(())
    }

    pub(super) fn verified(&self, slot: u8) -> Result<&FrameHashes, DecodeError> {
        match self.slots.get(usize::from(slot)).and_then(Option::as_ref) {
            Some(Slot::Verified(hashes)) => Ok(hashes),
            _ => Err(DecodeError::MissingReference),
        }
    }

    // Keep the ungrained key allocation shared with its caller. For other
    // producers retain only a weak identity, not another copy of the DPB.
    pub(super) fn observe(
        &mut self,
        frame: &Av2CodedFrame,
        raw: rav2d::Picture,
    ) -> Result<Reconstruction, DecodeError> {
        let transition = frame
            .output_transition
            .ok_or(DecodeError::MissingReference)?;
        let mask = frame
            .info()
            .refresh_mask()
            .ok_or(DecodeError::MissingReference)?;
        let kind = frame.header().obu_type;
        let header = raw
            .frame_hdr
            .as_ref()
            .ok_or(DecodeError::InconsistentPicture)?;
        if super::can_keep_key(frame.config().syntax(), kind) && transition.stored != 0 {
            let key = Arc::new(raw);
            self.commit(transition, mask, Some(Slot::Key(Arc::clone(&key))));
            return Ok(Reconstruction::Key(key));
        }
        let value = (!is_backend_key(header)).then(|| Slot::Native(Arc::downgrade(header)));
        self.commit(transition, mask, value);
        Ok(Reconstruction::Backend(raw))
    }

    pub(super) fn reconstruct(
        &mut self,
        decoder: &mut rav2d::Decoder,
        frame: &Av2CodedFrame,
        slot: u8,
        mode: OutputMode,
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
        let input = source.size;
        let size = info
            .coded_size(seq, None)
            .ok_or(DecodeError::MissingReference)?;
        let mask = info.refresh_mask().ok_or(DecodeError::MissingReference)?;
        let crop = config
            .visible_rect(size.0, size.1)
            .map_err(|_| DecodeError::InconsistentPicture)?;
        if frame.display_size() != Some((crop.2, crop.3)) || mask == 0 {
            return Err(DecodeError::InconsistentPicture);
        }
        let reference = self.slots[usize::from(slot)]
            .as_ref()
            .ok_or(DecodeError::MissingReference)?;
        let source = match (source.kind, reference) {
            (Av2ObuType::BridgeFrame, Slot::Bridge(value)) if value.size == input => {
                Reconstruction::Planar(Arc::clone(value))
            }
            (Av2ObuType::ClosedLoopKey | Av2ObuType::OpenLoopKey, Slot::Key(key))
                if (key.p.w as u32, key.p.h as u32) == input =>
            {
                Reconstruction::Key(Arc::clone(key))
            }
            (_, Slot::Native(header)) => read_slot(decoder, seq, slot, input, header)?,
            _ => return Err(DecodeError::InconsistentPicture),
        };
        let pixels = match seq.prefix.bit_depth() {
            8 => Pixels::Eight(prediction::predict(seq, input, size, |c, y| {
                source.row_u8(c, y)
            })?),
            10 => Pixels::Ten(prediction::predict(seq, input, size, |c, y| {
                source.row_u16(c, y)
            })?),
            _ => return Err(DecodeError::InconsistentPicture),
        };
        let result = Arc::new(Planar {
            size,
            chroma: seq.prefix.chroma_format_idc,
            pixels,
        });
        self.commit(transition, mask, Some(Slot::Bridge(Arc::clone(&result))));
        Ok(Picture {
            samples: Samples::Original(Reconstruction::Planar(result), mode),
            crop,
            chroma: seq.prefix.chroma_format_idc,
            order_hint: info.order_hint,
            requires_raw_hash: false,
        })
    }
}
