//! Filtered reference storage and the co-located fields needed by B direct.
//! A stored picture refers to its own inputs by identity and POC only. Keeping
//! pixels here recursively would retain all earlier pictures in the stream.

use std::sync::Arc;

use super::{
    DecodeError::MissingReference, Geometry, Macroblock, Motion, Pixels, Plane, Result, Rows,
};
use crate::picture::{Parity, Picture, PictureTracker, ReferenceClass, SliceReferences};

#[derive(Clone, Copy)]
struct Field {
    list: u8,
    index: u8,
    vector: [i16; 2],
}

struct CoLocatedMb {
    field: bool,
    slice: u32,
    fields: [Field; 16],
}

#[derive(Clone, Copy)]
struct Input {
    id: u32,
    fields: [i64; 2],
    target: Option<crate::picture::Parity>,
}

#[derive(Default)]
struct InputLists {
    field_picture: bool,
    lists: [Vec<Option<Input>>; 2],
}

#[derive(Default)]
struct Grid {
    blocks: Vec<CoLocatedMb>,
    inputs: Vec<InputLists>,
}

/// Only the first field of the current transaction can borrow samples
/// from the interleaved destination. Complete references own an immutable
/// surface that survives advancing the decoder.
#[derive(Clone)]
enum Surface {
    Complete {
        pixels: Arc<Pixels>,
        plane: Option<usize>,
    },
    FirstField(Parity),
}

#[derive(Clone)]
pub(super) struct Reference {
    pub id: u32,
    pub poc: i64,
    pub fields: [i64; 2],
    pub geometry: Geometry,
    surface: Surface,
    grid: Arc<Grid>,
}

pub(super) struct CoLocated {
    pub field: bool,
    pub target: Rows,
    pub list: usize,
    pub motion: Motion,
    pub picture: u32,
    pub poc: i64,
}

impl Reference {
    pub fn available(&self, source: Rows, target: Rows) -> bool {
        match self.surface {
            Surface::Complete { .. } => true,
            Surface::FirstField(first) => {
                source == Rows::from(first.other()) && target == Rows::from(first)
            }
        }
    }

    pub fn plane<'a>(&'a self, component: usize, destination: &'a Plane) -> &'a Plane {
        match &self.surface {
            Surface::Complete { pixels, plane } => &pixels.planes[plane.unwrap_or(component)],
            Surface::FirstField(_) => destination,
        }
    }

    pub fn order(&self, rows: Rows) -> i64 {
        rows.select(self.poc, self.fields)
    }

    /// §8.4.1.2.1, Table 8-8. Return the position actually consulted
    /// on the reference surface, including when that block was intra.
    pub fn collocated(
        &self,
        address: usize,
        cell: usize,
        rows: Rows,
        poc: i64,
        target: Option<crate::picture::Parity>,
    ) -> ((u32, u32), Rows, Option<CoLocated>) {
        let stride = self.geometry.stride();
        let pair = address - (address / stride % 2) * stride;
        let y = cell / 4;
        let parity = address / stride % 2;
        let field = self.grid.blocks.get(pair).is_some_and(|b| b.field);
        let (member, local) = match (rows.field(), field) {
            (false, true) => {
                let [top, bottom] = self.fields.map(|v| poc.abs_diff(v));
                (usize::from(top >= bottom), 2 * parity + y / 2)
            }
            (true, false) => (y / 2, 2 * y % 4),
            _ => (target.map_or(parity, |v| v as usize), y),
        };
        let index = pair + member * stride;
        let source = Rows::new(field, member);
        let line = if field {
            index / stride / 2 * 16
        } else {
            index / stride * 16
        };
        let position = (
            (index % stride * 16 + 4 * (cell % 4)) as u32,
            source.physical(line + 4 * local) as u32,
        );
        (
            position,
            source,
            self.at(index, 4 * local + cell % 4, source),
        )
    }

    fn at(&self, address: usize, cell: usize, rows: Rows) -> Option<CoLocated> {
        let mb = self.grid.blocks.get(address)?;
        let field = mb.fields[cell];
        if field.list == 2 {
            return None;
        }
        let list = usize::from(field.list);
        let inputs = self.grid.inputs.get(mb.slice as usize)?;
        let slot = if inputs.field_picture {
            field.index
        } else {
            rows.slot(field.index)
        };
        let Input {
            id: picture,
            fields,
            target,
        } = inputs.lists[list]
            .get(usize::from(slot))
            .copied()
            .flatten()?;
        let motion = Motion {
            field_target: target,
            index: field.index,
            index_coded: false,
            vector: field.vector,
            difference: None,
        };
        let target = motion.target(rows);
        let poc = target.select(fields[0].min(fields[1]), fields);
        Some(CoLocated {
            target,
            field: rows.field(),
            list,
            motion,
            picture,
            poc,
        })
    }
}

/// A surface can be promoted between fields. Its reference class is a
/// property of this slice's list entry, independent of stored pixels.
#[derive(Clone, Copy)]
pub(super) struct ResolvedReference<'a> {
    pub picture: &'a Reference,
    class: ReferenceClass,
}

impl ResolvedReference<'_> {
    pub fn is_long_term(self) -> bool {
        self.class == ReferenceClass::LongTerm
    }
}

#[derive(Clone, Default)]
pub(super) struct Store(Vec<Reference>);

impl Store {
    pub fn by_id(&self, id: u32) -> Option<&Reference> {
        self.0.iter().find(|r| r.id == id)
    }

    pub fn resolve(
        &self,
        refs: &SliceReferences,
        list: usize,
        index: u8,
    ) -> Result<ResolvedReference<'_>> {
        let missing = || MissingReference { list, index };
        let target = refs.lists[list]
            .get(usize::from(index))
            .copied()
            .flatten()
            .ok_or_else(missing)?;
        Ok(ResolvedReference {
            picture: self.by_id(target.id).ok_or_else(missing)?,
            class: target.class,
        })
    }

    fn grid(&self, picture: &Picture, blocks: &[Macroblock], plane: Option<usize>) -> Arc<Grid> {
        let inputs = picture
            .slices
            .iter()
            .map(|s| {
                // Preserve access-unit slice indices. A co-located block can
                // only name a list from this plane's decoding process.
                if s.colour_plane_id.map(usize::from) != plane {
                    return InputLists::default();
                }
                InputLists {
                    field_picture: s.field().is_some(),
                    lists: std::array::from_fn(|list| {
                        s.lists[list]
                            .iter()
                            .map(|target| {
                                let target = (*target)?;
                                let r = self.by_id(target.id)?;
                                Some(Input {
                                    id: r.id,
                                    fields: r.fields,
                                    target: target.field,
                                })
                            })
                            .collect()
                    }),
                }
            })
            .collect();
        let blocks = blocks
            .iter()
            .map(|mb| CoLocatedMb {
                field: mb.field_coded,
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
        Arc::new(Grid { blocks, inputs })
    }

    pub fn stage_field(
        &mut self,
        id: u32,
        picture: &Picture,
        first: Parity,
        geometry: Geometry,
        blocks: &[Macroblock],
        plane: Option<usize>,
    ) {
        // Direct mode consults only L1[0]. A second P or I field
        // never needs a separate co-located grid for this first field.
        let collocated = picture.slices.iter().any(|s| {
            s.colour_plane_id.map(usize::from) == plane
                && s.lists[1]
                    .first()
                    .copied()
                    .flatten()
                    .is_some_and(|target| target.id == id)
        });
        // An IDR may reuse an output identity. Never let the next field
        // resolve it to a surface from the preceding coded video sequence.
        self.0.retain(|r| r.id != id);
        let grid = if collocated {
            self.grid(picture, blocks, plane)
        } else {
            Arc::default()
        };
        self.0.push(Reference {
            id,
            poc: picture.poc,
            fields: picture.marked_fields(),
            geometry,
            surface: Surface::FirstField(first),
            grid,
        });
    }

    pub fn update(
        &mut self,
        tracker: &PictureTracker,
        id: u32,
        picture: &Picture,
        pixels: &Arc<Pixels>,
        blocks: &[Macroblock],
        plane: Option<usize>,
    ) {
        let mut retained = Vec::new();
        for entry in tracker.retained_references() {
            let key = entry.id;
            if key == id {
                retained.push(Reference {
                    id,
                    poc: picture.poc,
                    fields: picture.marked_fields(),
                    surface: Surface::Complete {
                        pixels: Arc::clone(pixels),
                        plane,
                    },
                    geometry: pixels.geometry.coding(plane.is_some()),
                    grid: self.grid(picture, blocks, plane),
                });
            } else if let Some(old) = self.by_id(key) {
                retained.push(old.clone());
            }
        }
        self.0 = retained;
    }
}
