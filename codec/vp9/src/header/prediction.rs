//! VP9 §§6.2.3–6.2.5. The header selects a reference *before* refresh.
//! Parsing records the selection without requiring any decoder state.
use std::num::NonZeroU32;

use wire_codec::{BitCursor, BitWrite, MsbBitWriter, WireCodecError, WireSchema};

use super::{Vp9CodecResult, Vp9FrameHeader, Vp9FrameHeaderKind, Vp9IntraFrameInfo};

/// One of the three active LAST, GOLDEN and ALTREF bindings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "vp9_reference", spec = media_standards::VP9, syntax = "6.2", semantics = "7.2")]
pub struct Vp9Reference {
    /// Reference buffer slot, in 0..=7. Multiple bindings may select the same slot.
    ref_frame_idx: u8,
    /// Temporal direction for motion vector prediction and compound pairing.
    pub ref_frame_sign_bias: bool,
}

impl Vp9Reference {
    pub fn slot(self) -> u8 {
        self.ref_frame_idx
    }
}

/// The first set `found_ref` flag selects a binding, not a buffer slot.
/// All three flags are zero for explicit dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Vp9SizeSource {
    Last,
    Golden,
    AltRef,
    Explicit([NonZeroU32; 2]),
}

impl Vp9SizeSource {
    const BINDINGS: [Self; 3] = [Self::Last, Self::Golden, Self::AltRef];
}

/// Only inter pictures carry these fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "vp9_inter_prediction", spec = media_standards::VP9, syntax = "6.2", semantics = "7.2")]
#[wire_scope(
    reference,
    syntax = "6.2",
    semantics = "7.2",
    doc = "Active reference binding in LAST, GOLDEN, ALTREF order."
)]
#[wire_scope(
    size_reference,
    syntax = "6.2.5",
    semantics = "7.2.5",
    doc = "Reference tested as the source of the coded dimensions."
)]
#[wire_transient(
    found_ref,
    syntax = "6.2.5",
    semantics = "7.2.5",
    doc = "Select this binding and terminate the reference search."
)]
pub struct Vp9InterPrediction {
    #[wire(skip)]
    pub references: [Vp9Reference; 3],
    #[wire(skip)]
    pub size: Vp9SizeSource,
    /// The presence flag is significant even if the values equal the coded size.
    #[wire(skip)]
    pub render_size: Option<[NonZeroU32; 2]>,
}

/// Resolved dimensions of a coded picture. A redisplay keeps both pairs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Vp9PictureSize {
    pub coded: [NonZeroU32; 2],
    pub render: [NonZeroU32; 2],
}

/// VP9 §7.2.4. Check both coded dimensions against the same reference.
/// The header needs one usable binding. Each inter block must also meet
/// this condition for the predictors it actually selects.
pub fn valid_reference_scale(reference: [usize; 2], current: [usize; 2]) -> bool {
    reference.into_iter().zip(current).all(|(source, target)| {
        source != 0 && source <= target.saturating_mul(2) && target <= source.saturating_mul(16)
    })
}

impl Vp9InterPrediction {
    pub(super) fn read<E>(
        b: &mut impl BitCursor,
        mut check: impl FnMut(u8) -> Result<(), E>,
    ) -> Result<Self, E>
    where
        E: From<WireCodecError> + std::fmt::Display,
    {
        let f = Self::F;
        let mut binding = |i| {
            b.scope_indexed(f.reference, i, |b| {
                let r = Vp9Reference::F;
                let ref_frame_idx = b.try_map_bits(r.ref_frame_idx, 3, |idx| {
                    let slot = idx as u8;
                    check(slot)?;
                    Ok::<_, E>(slot)
                })?;
                Ok::<_, E>(Vp9Reference {
                    ref_frame_idx,
                    ref_frame_sign_bias: b.bit(r.ref_frame_sign_bias)?,
                })
            })
        };
        let references = [binding(0)?, binding(1)?, binding(2)?];
        let mut choices = Vp9SizeSource::BINDINGS.into_iter().enumerate();
        let size = loop {
            let Some((i, source)) = choices.next() else {
                break Vp9SizeSource::Explicit(read_coded(b)?);
            };
            if b.scope_indexed(f.size_reference, i as u32, |b| b.bit(f.found_ref))? {
                break source;
            }
        };
        Ok(Self {
            references,
            size,
            render_size: read_render(b)?,
        })
    }

    pub(super) fn write(&self, bw: &mut MsbBitWriter) -> Vp9CodecResult<()> {
        for binding in self.references {
            bw.write_bits(3, binding.slot().into())?;
            bw.write_bit(binding.ref_frame_sign_bias);
        }
        for source in Vp9SizeSource::BINDINGS {
            bw.write_bit(source == self.size);
            if source == self.size {
                break;
            }
        }
        if let Vp9SizeSource::Explicit(size) = self.size {
            write_dimensions(bw, size)?;
        }
        write_render(bw, self.render_size)
    }

    /// Only the coded extent is inherited. The reference's display size
    /// cannot supply a missing render override on the current picture.
    pub fn picture_size(
        &self,
        lookup: impl FnOnce(u8) -> Option<[NonZeroU32; 2]>,
    ) -> Option<Vp9PictureSize> {
        let coded = match self.size {
            Vp9SizeSource::Last => lookup(self.references[0].slot())?,
            Vp9SizeSource::Golden => lookup(self.references[1].slot())?,
            Vp9SizeSource::AltRef => lookup(self.references[2].slot())?,
            Vp9SizeSource::Explicit(size) => size,
        };
        Some(Vp9PictureSize {
            coded,
            render: self.render_size.unwrap_or(coded),
        })
    }
}

impl Vp9FrameHeader {
    pub fn prediction(&self) -> Option<&Vp9InterPrediction> {
        match &self.kind {
            Vp9FrameHeaderKind::InterFrame { prediction, .. } => Some(prediction),
            _ => None,
        }
    }

    /// Resolve against the reference map *before* applying refresh_frame_flags.
    pub fn picture_size(
        &self,
        lookup: impl FnOnce(u8) -> Option<Vp9PictureSize>,
    ) -> Option<Vp9PictureSize> {
        match &self.kind {
            Vp9FrameHeaderKind::ShowExistingFrame {
                frame_to_show_map_idx,
            } => lookup(*frame_to_show_map_idx),
            Vp9FrameHeaderKind::KeyFrame { info, .. }
            | Vp9FrameHeaderKind::IntraOnly { info, .. } => Some(Vp9PictureSize {
                coded: [info.width, info.height],
                render: [info.render_width, info.render_height],
            }),
            Vp9FrameHeaderKind::InterFrame { prediction, .. } => {
                prediction.picture_size(|slot| Some(lookup(slot)?.coded))
            }
        }
    }
}

fn read_coded(b: &mut impl BitCursor) -> Result<[NonZeroU32; 2], WireCodecError> {
    let f = Vp9FrameHeader::F;
    Ok([
        dimension(b.u16_bits(f.frame_width_minus_1, 16)?),
        dimension(b.u16_bits(f.frame_height_minus_1, 16)?),
    ])
}

fn dimension(minus_one: u16) -> NonZeroU32 {
    NonZeroU32::new(u32::from(minus_one) + 1).unwrap()
}

fn read_render(b: &mut impl BitCursor) -> Result<Option<[NonZeroU32; 2]>, WireCodecError> {
    let f = Vp9FrameHeader::F;
    Ok(if b.bit(f.render_and_frame_size_different)? {
        Some([
            dimension(b.u16_bits(f.render_width_minus_1, 16)?),
            dimension(b.u16_bits(f.render_height_minus_1, 16)?),
        ])
    } else {
        None
    })
}

pub(super) fn read_frame_and_render_size_cursor(
    b: &mut impl BitCursor,
) -> Result<Vp9PictureSize, WireCodecError> {
    let coded = read_coded(b)?;
    Ok(Vp9PictureSize {
        coded,
        render: read_render(b)?.unwrap_or(coded),
    })
}

fn write_dimensions(bw: &mut MsbBitWriter, size: [NonZeroU32; 2]) -> Vp9CodecResult<()> {
    for dimension in size {
        bw.write_bits(16, u64::from(dimension.get() - 1))?;
    }
    Ok(())
}

fn write_render(bw: &mut MsbBitWriter, render: Option<[NonZeroU32; 2]>) -> Vp9CodecResult<()> {
    bw.write_bit(render.is_some());
    if let Some(size) = render {
        write_dimensions(bw, size)?;
    }
    Ok(())
}

pub(super) fn write_frame_and_render_size(
    bw: &mut MsbBitWriter,
    info: &Vp9IntraFrameInfo,
) -> Vp9CodecResult<()> {
    let coded = [info.width, info.height];
    let render = [info.render_width, info.render_height];
    write_dimensions(bw, coded)?;
    write_render(bw, (render != coded).then_some(render))
}
