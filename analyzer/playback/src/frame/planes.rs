//! Validated, tightly packed samples for one visible picture. The three
//! components always use the same storage width. Padding belongs to the codec.
use yams_diagnostics::{Diagnostic, Reason, reason};

use super::{Component, PlaneLayout};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoPlanes {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) layout: PlaneLayout,
    pub(super) storage: Storage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Storage {
    Bytes([Vec<u8>; 3]),
    Wide { depth: u8, data: [Vec<u16>; 3] },
}

#[derive(Debug, thiserror::Error)]
pub enum PlaneError {
    #[error("Unsupported video plane depth {0}")]
    Depth(u8),
    #[error("Invalid visible video dimensions {0}×{1}")]
    Dimensions(u32, u32),
    #[error("Invalid row count or width for {0:?}")]
    Shape(Component),
    #[error("Sample outside the {depth}-bit range in {component:?}")]
    Range { component: Component, depth: u8 },
    #[error("Video plane copy cancelled")]
    Cancelled,
}

impl Diagnostic for PlaneError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Depth(depth) => reason!("video.plane_depth", depth = *depth),
            Self::Dimensions(w, h) => reason!("video.plane_dimensions", width = *w, height = *h),
            Self::Shape(c) => reason!("video.plane_shape", component = *c as u8),
            Self::Range { component, depth } => reason!(
                "video.plane_range",
                component = *component as u8,
                depth = *depth
            ),
            Self::Cancelled => reason!("video.cancelled"),
        })
    }
}

impl VideoPlanes {
    /// Each callback yields just the visible rows of one coded component.
    /// No callback is made for absent components. Allocate only the destination
    /// width needed by the source depth, even when a codec computes in u16.
    pub fn try_from_rows<'a, T, Rows>(
        (width, height): (u32, u32),
        layout: PlaneLayout,
        depth: u8,
        mut rows: impl FnMut(Component) -> Rows,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<Self, PlaneError>
    where
        T: 'a + Copy + Into<u16>,
        Rows: Iterator<Item = &'a [T]>,
    {
        // Level 6.2 luma picture limit, including the 8192×4352 padded grid.
        if width == 0 || height == 0 || u64::from(width) * u64::from(height) > 35_651_584 {
            return Err(PlaneError::Dimensions(width, height));
        }
        let mut storage = match depth {
            8 => Storage::Bytes(Default::default()),
            9..=14 => Storage::Wide {
                depth,
                data: Default::default(),
            },
            _ => return Err(PlaneError::Depth(depth)),
        };
        for &component in layout.components() {
            if cancelled() {
                return Err(PlaneError::Cancelled);
            }
            let c = component as usize;
            let (w, h) = layout
                .dimensions(component, (width, height))
                .ok_or(PlaneError::Shape(component))?;
            let size = w as usize * h as usize;
            match &mut storage {
                Storage::Bytes(data) => data[c].reserve_exact(size),
                Storage::Wide { data, .. } => data[c].reserve_exact(size),
            }
            let mut source = rows(component);
            for y in 0..h {
                if y != 0 && y.is_multiple_of(32) && cancelled() {
                    return Err(PlaneError::Cancelled);
                }
                let row = source
                    .next()
                    .filter(|r| r.len() == w as usize)
                    .ok_or(PlaneError::Shape(component))?;
                if row.iter().any(|&v| v.into() >= 1u16 << depth) {
                    return Err(PlaneError::Range { component, depth });
                }
                let values = row.iter().copied().map(Into::<u16>::into);
                match &mut storage {
                    Storage::Bytes(data) => data[c].extend(values.map(|v| v as u8)),
                    Storage::Wide { data, .. } => data[c].extend(values),
                }
            }
            if source.next().is_some() {
                return Err(PlaneError::Shape(component));
            }
        }
        Ok(Self {
            width,
            height,
            layout,
            storage,
        })
    }

    pub fn bit_depth(&self) -> u8 {
        match self.storage {
            Storage::Bytes(_) => 8,
            Storage::Wide { depth, .. } => depth,
        }
    }

    pub fn as_u8(&self) -> Option<&[Vec<u8>; 3]> {
        match &self.storage {
            Storage::Bytes(planes) => Some(planes),
            Storage::Wide { .. } => None,
        }
    }

    pub fn as_u16(&self) -> Option<&[Vec<u16>; 3]> {
        match &self.storage {
            Storage::Bytes(_) => None,
            Storage::Wide { data, .. } => Some(data),
        }
    }

    /// Native component order, one value per visible sample. Monochrome
    /// chroma iterators are empty, even though RGB rendering uses a neutral.
    pub fn samples(
        &self,
        component: Component,
    ) -> impl ExactSizeIterator<Item = u16> + DoubleEndedIterator + '_ {
        let c = component as usize;
        let len = match &self.storage {
            Storage::Bytes(data) => data[c].len(),
            Storage::Wide { data, .. } => data[c].len(),
        };
        (0..len).map(move |i| self.sample(component, i))
    }

    pub(super) fn sample(&self, component: Component, i: usize) -> u16 {
        let c = component as usize;
        match &self.storage {
            Storage::Bytes(data) => u16::from(data[c][i]),
            Storage::Wide { data, .. } => data[c][i],
        }
    }
}
