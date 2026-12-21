//! Filtered reference storage and the co-located fields needed by B direct.
//! A stored picture refers to its own inputs by identity and POC only. Keeping
//! pixels here recursively would retain all earlier pictures in the stream.

use std::sync::Arc;

use super::{DecodeError::MissingReference, Macroblock, Motion, Pixels, Result};
use crate::picture::{Picture, PictureTracker, ReferenceSlot, SliceReferences};

#[derive(Clone, Copy)]
struct Field {
    list: u8,
    index: u8,
    vector: [i16; 2],
}

struct CoLocatedMb {
    slice: u32,
    fields: [Field; 16],
}

type InputLists = [Vec<Option<(u32, i64)>>; 2];

struct Grid {
    blocks: Vec<CoLocatedMb>,
    inputs: Vec<InputLists>,
}

#[derive(Clone)]
pub(super) struct Reference {
    pub id: u32,
    pub poc: i64,
    pub long_term: bool,
    pub pixels: Arc<Pixels>,
    grid: Arc<Grid>,
}

pub(super) struct CoLocated {
    pub list: usize,
    pub motion: Motion,
    pub picture: u32,
    pub poc: i64,
}

impl Reference {
    pub fn at(&self, address: usize, cell: usize) -> Option<CoLocated> {
        let mb = self.grid.blocks.get(address)?;
        let field = mb.fields[cell];
        if field.list == 2 {
            return None;
        }
        let list = usize::from(field.list);
        let (picture, poc) = self.grid.inputs.get(mb.slice as usize)?[list]
            .get(usize::from(field.index))
            .copied()
            .flatten()?;
        let motion = Motion {
            index: field.index,
            index_coded: false,
            vector: field.vector,
            difference: None,
        };
        Some(CoLocated {
            list,
            motion,
            picture,
            poc,
        })
    }
}

#[derive(Clone, Default)]
pub(super) struct Store(Vec<Reference>);

impl Store {
    pub fn by_id(&self, id: u32) -> Option<&Reference> {
        self.0.iter().find(|r| r.id == id)
    }

    pub fn resolve(&self, refs: &SliceReferences, list: usize, index: u8) -> Result<&Reference> {
        refs.lists[list]
            .get(usize::from(index))
            .copied()
            .flatten()
            .and_then(|id| self.by_id(id))
            .ok_or(MissingReference { list, index })
    }

    pub fn update(
        &mut self,
        tracker: &PictureTracker,
        id: u32,
        picture: &Picture,
        pixels: &Arc<Pixels>,
        blocks: &[Macroblock],
    ) {
        let mut retained = Vec::new();
        for (key, slot) in tracker.retained_references() {
            let long_term = matches!(slot, ReferenceSlot::Long(_));
            if key == id {
                let inputs = picture
                    .slices
                    .iter()
                    .map(|s| {
                        std::array::from_fn(|list| {
                            s.lists[list]
                                .iter()
                                .map(|key| key.and_then(|v| self.by_id(v)).map(|r| (r.id, r.poc)))
                                .collect()
                        })
                    })
                    .collect();
                let blocks = blocks
                    .iter()
                    .map(|mb| CoLocatedMb {
                        slice: mb.slice_index,
                        fields: mb.cells.map(|cell| {
                            let list = usize::from(cell.motion[0].is_none());
                            match cell.motion[list] {
                                Some(m) => Field {
                                    list: list as u8,
                                    index: m.index,
                                    vector: m.vector,
                                },
                                None => Field {
                                    list: 2,
                                    index: 0,
                                    vector: [0; 2],
                                },
                            }
                        }),
                    })
                    .collect();
                retained.push(Reference {
                    id,
                    poc: picture.poc,
                    long_term,
                    pixels: Arc::clone(pixels),
                    grid: Arc::new(Grid { blocks, inputs }),
                });
            } else if let Some(old) = self.by_id(key) {
                retained.push(Reference {
                    long_term,
                    ..old.clone()
                });
            }
        }
        self.0 = retained;
    }
}
