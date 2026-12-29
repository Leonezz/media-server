//! Reconstruct combined rectangular I/P/B-VOPs in decoding order.
//! Configuration comes from the active VOL. No container boundaries,
//! guessed timestamps or application-owned buffers enter prediction.
mod bidirectional;
mod compensation;
mod history;
mod motion;
mod prediction;
mod quant;
mod sample;
mod texture;

use super::{
    CodedPlane, CodingType, Layer, Plane,
    access::Configuration,
    clock::Origin,
    picture::{Combined, Macroblock, MacroblockType, Picture, Texture},
    plane::Prefix,
};
use crate::{
    VideoError, VideoResult,
    error::unsupported,
    raster::{Address, FrameLayout, Image, MacroblockMut, Rounding, Scan},
};
use bidirectional::Bidirectional;
use bytes::Buf;
use compensation::Prediction;
use history::{Colocated, History, Update, Vectors};
use motion::LumaPrecision;
use prediction::Predictors;
use quant::Quantiser;
use std::{fmt, num::NonZeroU8, sync::Arc};
use wire_codec::{ByteReader, WireDecodeWith};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

pub use crate::{motion::Direction, raster::Plane as ComponentPlane};
pub use sample::SampleDecoder;

/// Prepared syntax, allocation limits and quantisation for one active VOL.
pub struct Decoder {
    context: Combined,
    layout: FrameLayout,
    quantiser: Quantiser,
    obmc_disable: bool,
    precision: LumaPrecision,
    history: History,
}

impl fmt::Debug for Decoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Decoder")
            .field("context", &self.context)
            .finish_non_exhaustive()
    }
}

impl TryFrom<&Layer> for Decoder {
    type Error = VideoError;

    fn try_from(layer: &Layer) -> VideoResult<Self> {
        let (context, rect) = Combined::prepare(layer)?;
        let layout = context.frame_layout()?;
        Ok(Self {
            context,
            layout,
            quantiser: Quantiser::prepare(rect.tools.matrices.as_ref()),
            obmc_disable: rect.rectangle.obmc_disable,
            precision: if rect.tools.quarter_sample == Some(true) {
                LumaPrecision::Quarter
            } else {
                LumaPrecision::Half
            },
            history: History::new(context.resolution()),
        })
    }
}

#[derive(Clone)]
enum FrameSource {
    Bare { dimensions: (u16, u16) },
    Sample(Configuration),
}

/// A complete, display-cropped 8-bit Y/Cb/Cr 4:2:0 picture.
#[derive(Clone)]
pub struct DecodedFrame {
    header: Plane,
    source: FrameSource,
    image: Arc<Image>,
}

impl fmt::Debug for DecodedFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecodedFrame")
            .field("header", &self.header)
            .field("size", &self.dimensions())
            .finish_non_exhaustive()
    }
}

impl DecodedFrame {
    pub fn header(&self) -> &Plane {
        &self.header
    }
    pub fn dimensions(&self) -> (u16, u16) {
        match &self.source {
            FrameSource::Bare { dimensions } => *dimensions,
            FrameSource::Sample(config) => config.combined().dimensions(),
        }
    }
    /// The effective configuration of this framed sample, including
    /// when it ends the sequence. Bare VOP decoding has only a layer.
    pub fn configuration(&self) -> Option<&Configuration> {
        match &self.source {
            FrameSource::Bare { .. } => None,
            FrameSource::Sample(config) => Some(config),
        }
    }
    pub fn visible_rows(&self, plane: ComponentPlane) -> impl ExactSizeIterator<Item = &[u8]> {
        self.image.visible_rows(plane)
    }
}

impl Decoder {
    /// Decode one exact, coded VOP. A predictive picture uses the most
    /// recent successful reference of this layer. A B-VOP needs the future
    /// I/P and any past image used by its macroblocks. It replaces neither.
    /// Start a fresh decoder on a new VOL or a random-access seek.
    pub fn decode(
        &mut self,
        raw: impl Buf + Clone,
        cancelled: impl FnMut() -> bool,
    ) -> VideoResult<DecodedFrame> {
        self.decode_at(raw, Origin::default(), cancelled)
    }

    fn decode_at(
        &mut self,
        raw: impl Buf + Clone,
        origin: Origin,
        mut cancelled: impl FnMut() -> bool,
    ) -> VideoResult<DecodedFrame> {
        if cancelled() {
            return Err(VideoError::Cancelled);
        }
        let draft = Draft::new(self, origin, cancelled);
        let Prepared { frame, update } = Prepared::decode_with_exact(raw, draft)?;
        self.history.commit(update, &frame.image);
        Ok(frame)
    }
}

struct Prepared {
    frame: DecodedFrame,
    update: Update,
}

enum Reconstruction<'a> {
    Intra,
    Forward {
        source: &'a Image,
        vectors: motion::Row,
        colocated: Vec<Colocated>,
        fcode: NonZeroU8,
        rounding: Rounding,
    },
    Bidirectional(Bidirectional<'a>),
}

struct Pixels {
    image: Image,
    edges: Option<Predictors>,
}

impl Pixels {
    fn new(layout: &FrameLayout) -> Self {
        Self {
            image: layout.allocate(),
            edges: None,
        }
    }

    fn after_leading_skips(
        decoder: &Decoder,
        b: &Bidirectional<'_>,
        count: u32,
        mut cancelled: impl FnMut() -> bool,
    ) -> VideoResult<Self> {
        let mut pixels = Self::new(&decoder.layout);
        let columns = usize::from(decoder.context.columns());
        for i in 0..count as usize {
            if cancelled() {
                return Err(VideoError::Cancelled);
            }
            let mut block = target(&mut pixels.image, i / columns, i % columns)?;
            b.repeat()?.apply(&mut block, decoder.precision);
        }
        Ok(pixels)
    }
}

fn target(image: &mut Image, row: usize, column: usize) -> VideoResult<MacroblockMut<'_>> {
    image
        .macroblock(Address {
            scan: Scan::Frame,
            row,
            column,
        })
        .ctx(VideoError::Macroblock, |e| {
            frame!("mpeg_video.macroblock", row, column).with_reason(e.diagnostic())
        })
}

/// Only a complete transmitted macroblock warrants pixel and predictor storage.
struct Draft<'a, F> {
    decoder: &'a Decoder,
    origin: Origin,
    cancelled: F,
    reconstruction: Reconstruction<'a>,
    pixels: Option<Pixels>,
}

impl<'a, F> Draft<'a, F> {
    fn new(decoder: &'a Decoder, origin: Origin, cancelled: F) -> Self {
        Self {
            decoder,
            origin,
            cancelled,
            pixels: None,
            reconstruction: Reconstruction::Intra,
        }
    }
}

impl<F: FnMut() -> bool> Texture for Draft<'_, F> {
    fn begin(&mut self, prefix: Prefix, coded: &CodedPlane) -> VideoResult<()> {
        match prefix.coding {
            CodingType::Intra => return Ok(()),
            CodingType::Bidirectional => {
                let pair = self.decoder.history.between(prefix, self.origin)?;
                self.reconstruction = Reconstruction::Bidirectional(Bidirectional::new(
                    pair,
                    coded,
                    self.decoder.precision,
                )?);
                return Ok(());
            }
            CodingType::Sprite => {
                return Err(unsupported("vop_coding_type", u8::from(prefix.coding)));
            }
            CodingType::Predictive => {}
        }
        if !self.decoder.obmc_disable {
            return Err(unsupported("obmc_disable", 0u8));
        }
        let source = self.decoder.history.forward()?;
        let fcode = coded.vop_fcode_forward.ok_or(VideoError::Missing {
            syntax: "vop_fcode_forward",
        })?;
        let rounding = match coded.vop_rounding_type {
            Some(false) => Rounding::Up,
            Some(true) => Rounding::Down,
            None => {
                return Err(VideoError::Missing {
                    syntax: "vop_rounding_type",
                });
            }
        };
        self.reconstruction = Reconstruction::Forward {
            colocated: Vec::new(),
            source,
            vectors: motion::Row::new(self.decoder.context.columns()),
            fcode,
            rounding,
        };
        Ok(())
    }

    fn co_located_not_coded(&self, index: u32) -> VideoResult<bool> {
        let Reconstruction::Bidirectional(b) = &self.reconstruction else {
            return Err(VideoError::Missing {
                syntax: "co_located_not_coded",
            });
        };
        b.skipped(index)
    }

    fn macroblock(
        &mut self,
        coded: &CodedPlane,
        packet_start: u32,
        index: u32,
        mb: Macroblock,
    ) -> VideoResult<()> {
        if (self.cancelled)() {
            return Err(VideoError::Cancelled);
        }
        let columns = usize::from(self.decoder.context.columns());
        let row = index as usize / columns;
        let column = index as usize % columns;
        let vertical = coded
            .interlace
            .is_some_and(|flags| flags.alternate_vertical_scan_flag);
        let context = |e: &VideoError| {
            frame!("mpeg_video.macroblock", row, column).with_reason(e.diagnostic())
        };
        let inter = match &mut self.reconstruction {
            Reconstruction::Intra => None,
            Reconstruction::Bidirectional(b) => {
                let prediction = match b.restore(index, column == 0 || index == packet_start, &mb) {
                    Err(error @ VideoError::MissingReference { .. }) => return Err(error),
                    result => result.ctx(VideoError::Macroblock, context)?,
                };
                if self.pixels.is_none() {
                    // Leading skips consume no bits. Their count is exactly
                    // the index of the first transmitted macroblock, even
                    // across packet boundaries. Never expand a bad prefix.
                    if mb.kind() == MacroblockType::CoLocatedSkip {
                        return Ok(());
                    }
                    self.pixels = Some(Pixels::after_leading_skips(
                        self.decoder,
                        b,
                        index,
                        &mut self.cancelled,
                    )?);
                }
                Some(prediction)
            }
            Reconstruction::Forward {
                source,
                vectors,
                colocated,
                fcode,
                rounding,
            } => {
                // Intra and skipped neighbours both contribute zero vectors.
                // Check the differential before reserving a full frame.
                let motion = vectors
                    .restore(index as usize, packet_start as usize, mb.forward(), *fcode)
                    .ctx(VideoError::Macroblock, context)?;
                let intra = matches!(
                    mb.kind(),
                    MacroblockType::Intra | MacroblockType::IntraQuant
                );
                if colocated.is_empty() {
                    // Exactly one entry per MB. Reserve after validation so
                    // the Vec never doubles past the grid on a large P-VOP.
                    colocated.reserve_exact(columns * usize::from(self.decoder.context.rows()));
                }
                colocated.push(if mb.kind() == MacroblockType::Skipped {
                    Colocated::Skipped
                } else {
                    Colocated::Coded(motion)
                });
                (!intra).then_some(Prediction::Single(source, motion, *rounding))
            }
        };
        let pixels = self
            .pixels
            .get_or_insert_with(|| Pixels::new(&self.decoder.layout));
        let mut target = target(&mut pixels.image, row, column)?;
        let quant = &self.decoder.quantiser;
        if let Some(prediction) = inter {
            // A B-VOP never has intra edges. Start the P-VOP row only
            // on the first intra macroblock and invalidate it on skips.
            if let Some(edges) = &mut pixels.edges {
                edges.clear(index as usize);
            }
            prediction.apply(&mut target, self.decoder.precision);
            return texture::inter(&mut target, &mb, vertical, quant);
        }
        pixels
            .edges
            .get_or_insert_with(|| Predictors::new(self.decoder.context.columns()))
            .reconstruct(&mut target, &mb, packet_start, vertical, quant)
    }
}

impl<F: FnMut() -> bool> WireDecodeWith<Draft<'_, F>> for Prepared {
    type Error = VideoError;
    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        mut draft: Draft<'_, F>,
    ) -> VideoResult<Self> {
        let context = draft.decoder.context;
        let header = Picture::read_into(reader, context, &mut draft)?;
        // An all-implicit B reaches this point only after final alignment
        // succeeds. An uncoded VOP never enters bidirectional reconstruction.
        let image = match (draft.pixels, &draft.reconstruction) {
            (Some(pixels), _) => Arc::new(pixels.image),
            (None, Reconstruction::Bidirectional(b)) => b.repeated_image()?,
            (None, _) => return Err(unsupported("vop_coded", 0u8)),
        };
        if (draft.cancelled)() {
            return Err(VideoError::Cancelled);
        }
        let history = &draft.decoder.history;
        let update = match draft.reconstruction {
            Reconstruction::Intra => history.reference(&header, draft.origin, Vectors::Intra)?,
            Reconstruction::Forward { colocated, .. } => history.reference(
                &header,
                draft.origin,
                Vectors::Predictive(colocated.into_boxed_slice()),
            )?,
            Reconstruction::Bidirectional(b) => b.finish(),
        };
        Ok(Self {
            frame: DecodedFrame {
                header,
                source: FrameSource::Bare {
                    dimensions: context.dimensions(),
                },
                image,
            },
            update,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::visual::{Context, Header, Headers};

    #[test]
    fn a_bad_first_transmitted_vector_or_all_implicit_suffix_needs_no_pixel_grid() {
        let vol = b"\0\0\x01\x20\x08\xd4\x8d\x08\x00\x45\x01\x04\x02\x14\x38\x3f";
        let headers = Headers::decode_with_exact(&vol[..], Context::default()).unwrap();
        let Header::Layer(layer) = &headers.units()[0].header else {
            panic!()
        };
        for (future, bad, reason) in [
            // Skip, coded. The second macroblock has an invalid +32 delta.
            (
                &b"\0\0\x01\xb6\x55\xb9\x4d\xf7"[..],
                &b"\0\0\x01\xb6\x93\x81\x92\xc0\x09\x7f"[..],
                "mpeg_video.motion_range",
            ),
            // Both implicit. The alignment is followed by a surplus byte.
            (
                &b"\0\0\x01\xb6\x55\xb9\x4e"[..],
                &b"\0\0\x01\xb6\x93\x81\x92\x00"[..],
                "mpeg_video.invalid",
            ),
        ] {
            let mut d = Decoder::try_from(layer).unwrap();
            d.decode(
                &b"\0\0\x01\xb6\x11\x81\xc6\xc1\x3e\xdf\xc6\xdb\x7e"[..],
                || false,
            )
            .unwrap();
            d.decode(future, || false).unwrap();
            let mut draft = Draft::new(&d, Origin::default(), || false);
            let mut reader = ByteReader::from_slice(bad);
            let error = Picture::read_into(&mut reader, d.context, &mut draft).unwrap_err();
            assert_eq!(error.diagnostic().unwrap().code(), reason);
            if reason == "mpeg_video.invalid" {
                assert!(matches!(
                    error,
                    VideoError::Invalid {
                        field: "stuffing_bytes",
                        value: 1
                    }
                ));
            }
            assert!(matches!(
                draft.reconstruction,
                Reconstruction::Bidirectional(_)
            ));
            assert!(draft.pixels.is_none());
        }
    }
}
