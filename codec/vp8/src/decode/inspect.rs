//! Optional evidence owned by the decoded picture. Reference identities
//! are supplied by the caller and never participate in codec decisions.
use std::sync::Arc;

use super::{
    Component, Picture, Prediction, Quantizer, Read, Reference, Vector,
    control::Filter,
    picture::{Geometry, Tile},
    predictor,
    tokens::Levels,
    transform,
};
use crate::frame::{Vp8FrameHeader, Vp8Version};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CaptureMode {
    #[default]
    None,
    Blocks,
    /// Retain the raster map and, within the history budget, sample data.
    Samples,
    /// Reconstruct the picture but keep only one luma location and its
    /// corresponding chroma samples. No reference planes are pinned.
    Point(u32, u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct References<Id> {
    pub prior: [Option<Id>; 3],
    pub next: [Id; 3],
    pub used: [bool; 3],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Block {
    // Normalization shifts, excluding the boolean decoder lookahead.
    pub(super) control: [u32; 2],
    pub segment: Option<u8>,
    pub skip: Option<bool>,
    pub prediction: Prediction,
    pub quantizer: Quantizer,
    pub level: u8,
}

impl Block {
    pub fn reference(self) -> Option<Reference> {
        match self.prediction {
            Prediction::Inter { reference, .. } => Some(reference),
            _ => None,
        }
    }

    pub fn prediction_dimensions(self) -> (usize, usize) {
        match self.prediction {
            Prediction::Intra {
                luma: super::Luma::Subblocks(_),
                ..
            } => (4, 4),
            Prediction::Inter {
                motion: super::Motion::Split(layout, _),
                ..
            } => layout.dimensions(),
            _ => (16, 16),
        }
    }

    pub(super) fn second_order(self, levels: &Levels) -> Option<SecondOrder> {
        if self.skip == Some(true) || !self.prediction.separate_dc() {
            return None;
        }
        let scaled = self.quantizer.scale(&levels[24], 24);
        Some(SecondOrder {
            levels: levels[24],
            scaled,
            dc: transform::walsh(scaled),
        })
    }

    pub(super) fn coefficients(
        self,
        levels: &Levels,
        dc: Option<&SecondOrder>,
        i: usize,
    ) -> [i16; 16] {
        let mut scaled = self.quantizer.scale(&levels[i], i);
        if i < 16
            && let Some(group) = dc
        {
            scaled[0] = group.dc[i];
        }
        scaled
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecondOrder {
    pub levels: [i16; 16],
    pub scaled: [i16; 16],
    pub dc: [i16; 16],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sample {
    pub origin: (u32, u32),
    pub selected: usize,
    pub transform: usize,
    pub levels: [i16; 16],
    pub scaled: [i16; 16],
    pub second_order: Option<SecondOrder>,
    pub prediction: [u8; 16],
    pub integer: Option<[u8; 16]>,
    pub reads: Vec<Read>,
    pub residual: [i16; 16],
    pub before: [u8; 16],
    pub filtered: Option<[u8; 16]>,
}

#[derive(Debug, Clone, Copy, thiserror::Error, PartialEq, Eq)]
pub enum ProbeError {
    #[error("sample lies outside the visible picture")]
    Outside,
    #[error("sample history was not requested for this location")]
    NoSamples,
    #[error("full sample history exceeds the VP8 inspection budget")]
    Budget,
    #[error("prediction requires a missing reference picture")]
    MissingReference,
    #[error("sample replay disagrees with the reconstruction")]
    Mismatch,
}

pub struct Inspection {
    size: Geometry,
    pub version: Vp8Version,
    pub simple: bool,
    pub sharpness: u8,
    control_start: u64,
    blocks: Vec<Block>,
    samples: Result<Samples, ProbeError>,
}

enum Samples {
    Full {
        references: Option<[Arc<Picture>; 3]>,
        levels: Vec<Levels>,
        before: Picture,
        filtered: Option<Arc<Picture>>,
    },
    Point(Box<Selected>),
}

struct Selected {
    point: (u32, u32),
    index: usize,
    block: Block,
    planes: [Result<Sample, ProbeError>; 3],
}

pub(super) enum Recording {
    Map {
        blocks: Vec<Block>,
        levels: Result<Vec<Levels>, ProbeError>,
    },
    Point {
        x: u32,
        y: u32,
        index: Option<usize>,
        target: Option<Box<(Block, Levels)>>,
    },
}

impl Recording {
    pub fn start(mode: CaptureMode, size: Geometry) -> Option<Self> {
        // At most three prediction sources, reconstruction before/after
        // filtering and the signed coefficients. The map has its own bound
        // (the padded picture limit) and remains available without history.
        const HISTORY_BYTES: usize = 64 * 1024 * 1024;
        let levels = match mode {
            CaptureMode::None => return None,
            CaptureMode::Point(x, y) => {
                return Some(Self::Point {
                    x,
                    y,
                    index: size.index(x, y),
                    target: None,
                });
            }
            CaptureMode::Blocks => Err(ProbeError::NoSamples),
            CaptureMode::Samples
                if size.count() > HISTORY_BYTES / (5 * 384 + size_of::<Levels>()) =>
            {
                Err(ProbeError::Budget)
            }
            CaptureMode::Samples => Ok(Vec::with_capacity(size.count())),
        };
        Some(Self::Map {
            blocks: Vec::with_capacity(size.count()),
            levels,
        })
    }

    pub fn record(&mut self, address: usize, block: Block, raw: &Levels) {
        match self {
            Self::Map { blocks, levels } => {
                blocks.push(block);
                if let Ok(levels) = levels {
                    levels.push(*raw);
                }
            }
            Self::Point { index, target, .. } if *index == Some(address) => {
                *target = Some(Box::new((block, *raw)));
            }
            Self::Point { .. } => {}
        }
    }

    pub fn before_filter(
        self,
        header: &Vp8FrameHeader,
        filter: Filter,
        size: Geometry,
        references: Option<&[Arc<Picture>; 3]>,
        before: &Picture,
    ) -> Inspection {
        let version = header.version;
        let (blocks, samples) = match self {
            Self::Map { blocks, levels } => (
                blocks,
                levels.map(|levels| Samples::Full {
                    levels,
                    before: before.clone(),
                    references: references.cloned(),
                    filtered: None,
                }),
            ),
            Self::Point {
                x,
                y,
                index,
                target,
            } => {
                let sample = index
                    .zip(target)
                    .ok_or(ProbeError::Outside)
                    .map(|(index, target)| {
                        let (block, levels) = *target;
                        let planes = Component::ALL.map(|c| {
                            capture((x, y), c, block, &levels, version, references, before)
                        });
                        Samples::Point(Box::new(Selected {
                            point: (x, y),
                            index,
                            block,
                            planes,
                        }))
                    });
                (Vec::new(), sample)
            }
        };
        Inspection {
            size,
            version,
            simple: filter.simple,
            sharpness: filter.sharpness,
            control_start: 8 * header.uncompressed_header_len() as u64,
            blocks,
            samples,
        }
    }
}

impl Inspection {
    pub(super) fn after_filter(&mut self, picture: &Arc<Picture>) {
        match &mut self.samples {
            Ok(Samples::Full { filtered, .. }) => *filtered = Some(Arc::clone(picture)),
            Ok(Samples::Point(point)) => {
                for (component, sample) in Component::ALL.into_iter().zip(&mut point.planes) {
                    if let Ok(sample) = sample
                        && (!self.simple || component == Component::Y)
                    {
                        sample.filter_window(picture, component);
                    }
                }
            }
            Err(_) => {}
        }
    }

    /// The full raster map. Point-only replay exposes just block_at().
    pub fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    /// Physical bits of the macroblock control group relative to the
    /// complete VP8 frame. A group can retire no bits at all.
    pub fn origin(&self, x: u32, y: u32) -> Option<std::ops::Range<u64>> {
        let (_, block) = self.block_at(x, y)?;
        let [start, end] = block.control.map(|v| self.control_start + u64::from(v));
        (start < end).then_some(start..end)
    }

    pub fn coded_size(&self) -> (u32, u32) {
        (
            (self.size.columns * 16) as u32,
            (self.size.rows * 16) as u32,
        )
    }
    pub fn visible_size(&self) -> (u32, u32) {
        (self.size.width, self.size.height)
    }

    pub fn block_at(&self, x: u32, y: u32) -> Option<(usize, &Block)> {
        let index = self.size.index(x, y)?;
        if let Ok(Samples::Point(p)) = &self.samples {
            return (p.index == index).then_some((index, &p.block));
        }
        self.blocks.get(index).map(|block| (index, block))
    }

    /// Input coordinates are always luma coordinates. Motion units are
    /// quarter samples in luma and eighth samples in chroma.
    pub fn motion(&self, x: u32, y: u32, component: Component) -> Option<Vector> {
        let (_, block) = self.block_at(x, y)?;
        let side = component.side();
        predictor::motion(
            block.prediction,
            tile(x, y, component),
            self.version,
            (side * self.size.columns, side * self.size.rows),
        )
    }

    pub fn sample(&self, x: u32, y: u32, component: Component) -> Result<Sample, ProbeError> {
        let index = self.size.index(x, y).ok_or(ProbeError::Outside)?;
        match self.samples.as_ref().map_err(|e| *e)? {
            Samples::Point(point) if point.point == (x, y) => {
                point.planes[component as usize].clone()
            }
            Samples::Point(_) => Err(ProbeError::NoSamples),
            Samples::Full {
                references,
                levels,
                before,
                filtered,
            } => {
                let mut sample = capture(
                    (x, y),
                    component,
                    self.blocks[index],
                    &levels[index],
                    self.version,
                    references.as_ref(),
                    before,
                )?;
                if let Some(picture) = filtered
                    && (!self.simple || component == Component::Y)
                {
                    sample.filter_window(picture, component);
                }
                Ok(sample)
            }
        }
    }
}

impl Sample {
    fn filter_window(&mut self, picture: &Picture, component: Component) {
        self.filtered = Some(
            picture
                .plane(component)
                .window(self.origin.0 as usize, self.origin.1 as usize),
        );
    }
}

fn capture(
    (x, y): (u32, u32),
    component: Component,
    block: Block,
    levels: &Levels,
    version: Vp8Version,
    references: Option<&[Arc<Picture>; 3]>,
    unfiltered: &Picture,
) -> Result<Sample, ProbeError> {
    let t = tile(x, y, component);
    let i = t.index();
    let second_order = if component == Component::Y {
        block.second_order(levels)
    } else {
        None
    };
    let scaled = block.coefficients(levels, second_order.as_ref(), i);
    let residual = transform::cosine(scaled);
    let source = match block.reference() {
        Some(reference) => {
            references.ok_or(ProbeError::MissingReference)?[reference as usize].as_ref()
        }
        None => unfiltered,
    };
    let div = 16 / component.side();
    let selected = (y as usize / div % 4) * 4 + x as usize / div % 4;
    let mut reads = Vec::new();
    let estimate = predictor::predict(
        source.plane(component),
        t,
        block.prediction,
        version,
        Some(selected),
        |read| reads.push(read),
    );
    let before = unfiltered.plane(component).window(t.x, t.y);
    if super::reconstruct(estimate.pixels, residual) != before {
        return Err(ProbeError::Mismatch);
    }
    Ok(Sample {
        origin: (t.x as u32, t.y as u32),
        selected,
        transform: i,
        levels: levels[i],
        scaled,
        second_order,
        prediction: estimate.pixels,
        integer: estimate.integer,
        reads,
        residual,
        before,
        filtered: None,
    })
}

fn tile(x: u32, y: u32, component: Component) -> Tile {
    let scale = 16 / component.side();
    Tile {
        component,
        x: (x as usize / scale) & !3,
        y: (y as usize / scale) & !3,
    }
}
