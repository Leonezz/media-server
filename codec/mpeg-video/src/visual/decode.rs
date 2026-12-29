//! Reconstruct combined rectangular I/P/B-VOPs in decoding order.
//! Configuration comes from the active VOL. No container boundaries,
//! guessed timestamps or application-owned buffers enter prediction.
mod bidirectional;
mod compensation;
mod history;
mod motion;
mod prediction;
mod quant;
mod texture;

use super::{
    CodedPlane, CodingType, Layer, Plane,
    picture::{Combined, Macroblock, MacroblockType, Picture, Texture},
    plane::Prefix,
};
use crate::{
    VideoError, VideoResult,
    error::unsupported,
    raster::{Address, FrameLayout, Image, Rounding, RowAlignment, Sampling, Scan},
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
        let layout = FrameLayout::try_new(
            context.dimensions(),
            RowAlignment::Macroblock,
            Sampling::Yuv420,
        )?;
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
            history: History::new(rect.layer.timing.vop_time_increment_resolution),
        })
    }
}

/// A complete, display-cropped 8-bit Y/Cb/Cr 4:2:0 picture.
#[derive(Clone)]
pub struct DecodedFrame {
    header: Plane,
    size: (u16, u16),
    image: Arc<Image>,
}

impl fmt::Debug for DecodedFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecodedFrame")
            .field("header", &self.header)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl DecodedFrame {
    pub fn header(&self) -> &Plane {
        &self.header
    }
    pub fn dimensions(&self) -> (u16, u16) {
        self.size
    }
    pub fn visible_rows(&self, plane: ComponentPlane) -> impl ExactSizeIterator<Item = &[u8]> {
        self.image.visible_rows(plane)
    }
}

impl Decoder {
    /// Decode one exact, coded VOP. A predictive picture uses the most
    /// recent successful reference of this layer. Bidirectional pictures
    /// need both anchors in decoding order and never replace them.
    /// Start a fresh decoder
    /// when activating a new VOL or seeking to a random access point.
    pub fn decode(
        &mut self,
        raw: impl Buf + Clone,
        mut cancelled: impl FnMut() -> bool,
    ) -> VideoResult<DecodedFrame> {
        if cancelled() {
            return Err(VideoError::Cancelled);
        }
        let draft = Draft {
            decoder: self,
            cancelled,
            pixels: None,
            reconstruction: Reconstruction::Intra,
        };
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

/// Only a complete first macroblock warrants pixel and predictor storage.
struct Draft<'a, F> {
    decoder: &'a Decoder,
    cancelled: F,
    reconstruction: Reconstruction<'a>,
    pixels: Option<Pixels>,
}

impl<F: FnMut() -> bool> Texture for Draft<'_, F> {
    fn begin(&mut self, prefix: Prefix, coded: &CodedPlane) -> VideoResult<()> {
        match prefix.coding {
            CodingType::Intra => return Ok(()),
            CodingType::Bidirectional => {
                let pair = self.decoder.history.between(prefix)?;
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
            Reconstruction::Bidirectional(b) => Some(
                b.restore(index, column == 0 || index == packet_start, &mb)
                    .ctx(VideoError::Macroblock, context)?,
            ),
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
                colocated.push(if mb.kind() == MacroblockType::Skipped {
                    Colocated::Skipped
                } else {
                    Colocated::Coded(motion)
                });
                (!intra).then_some(Prediction::Single(source, motion, *rounding))
            }
        };
        let pixels = self.pixels.get_or_insert_with(|| Pixels {
            image: self.decoder.layout.allocate(),
            edges: None,
        });
        let mut target = pixels
            .image
            .macroblock(Address {
                scan: Scan::Frame,
                row,
                column,
            })
            .ctx(VideoError::Macroblock, context)?;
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
        let pixels = draft.pixels.ok_or_else(|| unsupported("vop_coded", 0u8))?;
        if (draft.cancelled)() {
            return Err(VideoError::Cancelled);
        }
        let history = &draft.decoder.history;
        let update = match draft.reconstruction {
            Reconstruction::Intra => history.reference(&header, Vectors::Intra)?,
            Reconstruction::Forward { colocated, .. } => {
                history.reference(&header, Vectors::Predictive(colocated.into_boxed_slice()))?
            }
            Reconstruction::Bidirectional(b) => b.finish(),
        };
        Ok(Self {
            frame: DecodedFrame {
                header,
                size: context.dimensions(),
                image: Arc::new(pixels.image),
            },
            update,
        })
    }
}
