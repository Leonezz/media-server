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
use crate::frame::Vp8Version;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CaptureMode {
    #[default]
    None,
    Blocks,
    Samples,
}

#[derive(Debug, Clone, Copy)]
pub struct References<Id> {
    pub prior: [Option<Id>; 3],
    pub next: [Id; 3],
    pub used: [bool; 3],
}

#[derive(Clone, Copy, Debug)]
pub struct Block {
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

pub struct SecondOrder {
    pub levels: [i16; 16],
    pub scaled: [i16; 16],
    pub dc: [i16; 16],
}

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
    #[error("sample history was not retained")]
    NoSamples,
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
    pub(super) blocks: Vec<Block>,
    samples: Option<Samples>,
}

struct Samples {
    references: Option<[Arc<Picture>; 3]>,
    levels: Vec<Levels>,
    before: Picture,
    filtered: Option<Arc<Picture>>,
}

pub(super) struct Recording {
    pub blocks: Vec<Block>,
    pub levels: Option<Vec<Levels>>,
}

impl Recording {
    pub fn start(mode: CaptureMode, size: Geometry) -> Option<Self> {
        if mode == CaptureMode::None {
            return None;
        }
        // At most three prediction sources, reconstruction before/after
        // filtering and the signed coefficients. Keep the block map at 4K.
        const LIMIT: usize = 64 * 1024 * 1024;
        let collect =
            mode == CaptureMode::Samples && size.count() <= LIMIT / (5 * 384 + size_of::<Levels>());
        Some(Self {
            blocks: Vec::with_capacity(size.count()),
            levels: collect.then(|| Vec::with_capacity(size.count())),
        })
    }

    pub fn finish(
        self,
        version: Vp8Version,
        filter: Filter,
        size: Geometry,
        references: Option<&[Arc<Picture>; 3]>,
        before: Option<Picture>,
        filtered: &Arc<Picture>,
    ) -> Inspection {
        let samples = self.levels.zip(before).map(|(levels, before)| Samples {
            levels,
            before,
            references: references.cloned(),
            filtered: filter.enabled.then(|| Arc::clone(filtered)),
        });
        Inspection {
            size,
            version,
            simple: filter.simple,
            sharpness: filter.sharpness,
            blocks: self.blocks,
            samples,
        }
    }
}

impl Inspection {
    pub fn blocks(&self) -> &[Block] {
        &self.blocks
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
        if x >= self.size.width || y >= self.size.height {
            return None;
        }
        let index = (y as usize / 16) * self.size.columns + x as usize / 16;
        self.blocks.get(index).map(|block| (index, block))
    }

    /// Input coordinates are always luma coordinates. Motion units are
    /// quarter samples in luma and eighth samples in chroma.
    pub fn motion(&self, x: u32, y: u32, component: Component) -> Option<Vector> {
        let (_, block) = self.block_at(x, y)?;
        predictor::motion(block.prediction, tile(x, y, component), self.version)
    }

    pub fn sample(&self, x: u32, y: u32, component: Component) -> Result<Sample, ProbeError> {
        let (index, block) = self.block_at(x, y).ok_or(ProbeError::Outside)?;
        let samples = self.samples.as_ref().ok_or(ProbeError::NoSamples)?;
        let levels = &samples.levels[index];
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
            Some(reference) => samples
                .references
                .as_ref()
                .ok_or(ProbeError::MissingReference)?[reference as usize]
                .as_ref(),
            None => &samples.before,
        };
        let div = 16 / component.side();
        let selected = (y as usize / div % 4) * 4 + x as usize / div % 4;
        let mut reads = Vec::new();
        let estimate = predictor::predict(
            source.plane(component),
            t,
            block.prediction,
            self.version,
            Some(selected),
            |read| reads.push(read),
        );
        let before = samples.before.plane(component).window(t.x, t.y);
        if super::reconstruct(estimate.pixels, residual) != before {
            return Err(ProbeError::Mismatch);
        }
        let filtered = samples
            .filtered
            .as_ref()
            .filter(|_| !self.simple || component == Component::Y)
            .map(|picture| picture.plane(component).window(t.x, t.y));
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
            filtered,
        })
    }
}

fn tile(x: u32, y: u32, component: Component) -> Tile {
    let scale = 16 / component.side();
    Tile {
        component,
        x: (x as usize / scale) & !3,
        y: (y as usize / scale) & !3,
    }
}
