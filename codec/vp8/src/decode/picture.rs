//! Padded 4:2:0 reference pictures. Prediction and filtering operate on
//! whole macroblocks. Only the visible rectangle is exported for display.
use super::{DecodeError, prediction::Position};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Component {
    Y,
    U,
    V,
}

impl Component {
    pub(super) const ALL: [Self; 3] = [Self::Y, Self::U, Self::V];

    pub(super) fn side(self) -> usize {
        if self == Self::Y { 16 } else { 8 }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Geometry {
    pub width: u32,
    pub height: u32,
    pub columns: usize,
    pub rows: usize,
}

impl Geometry {
    pub fn new(width: u16, height: u16) -> Result<Self, DecodeError> {
        let columns = usize::from(width).div_ceil(16);
        let rows = usize::from(height).div_ceil(16);
        // Bound the candidate, three live reference planes, row state and
        // inspection before allocating any image-sized buffer.
        if columns * rows > (8192 * 4320) / 256 {
            return Err(DecodeError::Dimensions { width, height });
        }
        Ok(Self {
            width: width.into(),
            height: height.into(),
            columns,
            rows,
        })
    }

    pub fn count(self) -> usize {
        self.columns * self.rows
    }

    pub fn index(self, x: u32, y: u32) -> Option<usize> {
        (x < self.width && y < self.height)
            .then(|| y as usize / 16 * self.columns + x as usize / 16)
    }

    pub fn at(self, index: usize) -> Position {
        Position {
            column: index % self.columns,
            row: index / self.columns,
            columns: self.columns,
            rows: self.rows,
        }
    }
}

#[derive(Clone)]
pub struct Plane {
    pub(super) data: Vec<u8>,
    pub(super) stride: usize,
    pub(super) lines: usize,
}

impl Plane {
    pub fn stride(&self) -> usize {
        self.stride
    }
    pub fn samples(&self) -> &[u8] {
        &self.data
    }

    pub(super) fn get(&self, x: usize, y: usize) -> u8 {
        self.data[y * self.stride + x]
    }

    pub(super) fn window(&self, x: usize, y: usize) -> [u8; 16] {
        std::array::from_fn(|i| self.get(x + i % 4, y + i / 4))
    }
}

#[derive(Clone)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub(super) planes: [Plane; 3],
}

impl Picture {
    pub(super) fn new(size: Geometry) -> Self {
        let planes = Component::ALL.map(|c| {
            let stride = size.columns * c.side();
            let lines = size.rows * c.side();
            Plane {
                data: vec![0; stride * lines],
                stride,
                lines,
            }
        });
        Self {
            width: size.width,
            height: size.height,
            planes,
        }
    }

    pub fn plane(&self, c: Component) -> &Plane {
        &self.planes[c as usize]
    }

    pub fn visible(&self, c: Component) -> impl Iterator<Item = &[u8]> {
        let div = 16 / c.side();
        let width = (self.width as usize).div_ceil(div);
        let height = (self.height as usize).div_ceil(div);
        let plane = self.plane(c);
        plane
            .data
            .chunks_exact(plane.stride)
            .take(height)
            .map(move |row| &row[..width])
    }
}

#[derive(Clone, Copy)]
pub(super) struct Tile {
    pub component: Component,
    pub x: usize,
    pub y: usize,
}

impl Tile {
    pub fn from_index(pos: Position, i: usize) -> Self {
        let (component, local) = if i < 16 {
            (Component::Y, i)
        } else if i < 20 {
            (Component::U, i - 16)
        } else {
            (Component::V, i - 20)
        };
        let side = component.side();
        Self {
            component,
            x: pos.column * side + (local * 4) % side,
            y: pos.row * side + local * 4 / side * 4,
        }
    }

    pub fn local(self) -> usize {
        let side = self.component.side();
        (self.y % side / 4) * (side / 4) + self.x % side / 4
    }

    pub fn index(self) -> usize {
        self.local()
            + match self.component {
                Component::Y => 0,
                Component::U => 16,
                Component::V => 20,
            }
    }
}
