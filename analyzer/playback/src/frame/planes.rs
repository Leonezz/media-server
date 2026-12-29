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
    auxiliary: Option<Box<Auxiliary>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Auxiliary {
    alpha: Option<AlphaPlane>,
    fields: Option<ChromaRows>,
}

/// A picture may interleave chroma throughout, or make the choice
/// between frame and field sampling independently per coding region.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ChromaRows {
    Interleaved,
    Regions {
        origin: (usize, usize),
        tile: (usize, usize),
        stride: usize,
        mask: Vec<bool>,
    },
}

impl ChromaRows {
    fn field(&self, x: usize, y: usize) -> bool {
        match self {
            Self::Interleaved => true,
            Self::Regions {
                origin,
                tile,
                stride,
                mask,
            } => {
                let col = (x + origin.0) / tile.0;
                let row = (y + origin.1) / tile.1;
                mask[row * stride + col]
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Storage {
    Bytes([Vec<u8>; 3]),
    Wide { depth: u8, data: [Vec<u16>; 3] },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AlphaPlane {
    depth: u8,
    values: Vec<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlphaSample {
    pub bit_depth: u8,
    pub value: u16,
}

impl AlphaSample {
    pub fn to_u8(self) -> u8 {
        if self.bit_depth == 16 {
            ((u32::from(self.value) + 128) / 257) as u8
        } else {
            self.value as u8
        }
    }
}

fn check_values(
    values: &[u16],
    depth: u8,
    error: PlaneError,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<(), PlaneError> {
    let max = u16::MAX >> (16 - depth);
    for chunk in values.chunks(32 * 1024) {
        if cancelled() {
            return Err(PlaneError::Cancelled);
        }
        if depth < 16 && chunk.iter().any(|&v| v > max) {
            return Err(error);
        }
    }
    Ok(())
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
    #[error("Invalid alpha plane for {0}-bit opacity")]
    Alpha(u8),
    #[error("Chroma sampling grid does not match the visible planes")]
    ChromaRows,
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
            Self::Alpha(depth) => reason!("video.alpha_plane", depth = *depth),
            Self::ChromaRows => reason!("video.chroma_rows"),
            Self::Cancelled => reason!("video.cancelled"),
        })
    }
}

impl VideoPlanes {
    fn check_size(width: u32, height: u32) -> Result<(), PlaneError> {
        // Level 6.2 luma picture limit, including the 8192×4352 padded grid.
        if width == 0 || height == 0 || u64::from(width) * u64::from(height) > 35_651_584 {
            return Err(PlaneError::Dimensions(width, height));
        }
        Ok(())
    }

    /// Adopt tightly packed 9–16 bit storage directly from a decoder.
    /// Padding and samples for absent components are not part of the view.
    pub fn try_from_wide(
        (width, height): (u32, u32),
        layout: PlaneLayout,
        depth: u8,
        data: [Vec<u16>; 3],
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<Self, PlaneError> {
        Self::check_size(width, height)?;
        if !(9..=16).contains(&depth) {
            return Err(PlaneError::Depth(depth));
        }
        for component in Component::ALL {
            let values = &data[component as usize];
            let count = layout
                .dimensions(component, (width, height))
                .map_or(0, |(w, h)| w as usize * h as usize);
            if values.len() != count {
                return Err(PlaneError::Shape(component));
            }
            check_values(
                values,
                depth,
                PlaneError::Range { component, depth },
                &mut cancelled,
            )?;
        }
        Ok(Self {
            width,
            height,
            layout,
            storage: Storage::Wide { depth, data },
            auxiliary: None,
        })
    }

    /// Attach full-resolution opacity. Its precision is independent of the
    /// three colour channels and it does not participate in colour transforms.
    pub fn with_alpha(
        mut self,
        depth: u8,
        values: Vec<u16>,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<Self, PlaneError> {
        if !matches!(depth, 8 | 16) || values.len() != self.width as usize * self.height as usize {
            return Err(PlaneError::Alpha(depth));
        }
        check_values(&values, depth, PlaneError::Alpha(depth), &mut cancelled)?;
        self.auxiliary.get_or_insert_default().alpha = Some(AlphaPlane { depth, values });
        Ok(self)
    }

    pub fn alpha(&self) -> Option<(u8, &[u16])> {
        self.auxiliary
            .as_ref()?
            .alpha
            .as_ref()
            .map(|plane| (plane.depth, plane.values.as_slice()))
    }

    pub(super) fn opacity(&self, i: usize) -> Option<AlphaSample> {
        let a = self.auxiliary.as_ref()?.alpha.as_ref()?;
        Some(AlphaSample {
            bit_depth: a.depth,
            value: a.values[i],
        })
    }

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
        Self::check_size(width, height)?;
        let mut storage = match depth {
            8 => Storage::Bytes(Default::default()),
            9..=16 => Storage::Wide {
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
                if depth < 16 && row.iter().any(|&v| v.into() > (u16::MAX >> (16 - depth))) {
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
            auxiliary: None,
        })
    }

    /// Whole-picture field sampling, starting at the top field. Each
    /// field must have at least one visible chroma row. Unlike a cropped
    /// region map, this layout needs no coding grid or padding.
    pub fn with_interleaved_chroma(mut self) -> Result<Self, PlaneError> {
        if self.layout != PlaneLayout::Yuv420 || self.height.div_ceil(2) < 2 {
            return Err(PlaneError::ChromaRows);
        }
        self.auxiliary.get_or_insert_default().fields = Some(ChromaRows::Interleaved);
        Ok(self)
    }

    /// Associate alternate 4:2:0 rows with the corresponding field.
    /// The mask covers whole coding regions, including cropped padding.
    pub fn with_field_chroma(
        mut self,
        geometry: crate::model::PictureGeometry,
        tile: (u32, u32),
        mask: Vec<bool>,
    ) -> Result<Self, PlaneError> {
        let crop = geometry.crop;
        let (w, h) = (geometry.coded_width, geometry.coded_height);
        let (tw, th) = tile;
        if self.layout != PlaneLayout::Yuv420
            || (crop.width, crop.height) != (self.width, self.height)
            || tw == 0
            || th == 0
            || !tw.is_multiple_of(2)
            || !th.is_multiple_of(4)
            || !w.is_multiple_of(tw)
            || !h.is_multiple_of(th)
            || !crop.x.is_multiple_of(2)
            || !crop.y.is_multiple_of(4)
            || !crop.height.is_multiple_of(4)
            || crop.x.checked_add(crop.width).is_none_or(|x| x > w)
            || crop.y.checked_add(crop.height).is_none_or(|y| y > h)
            || u64::from(w / tw) * u64::from(h / th) != mask.len() as u64
        {
            return Err(PlaneError::ChromaRows);
        }
        self.auxiliary.get_or_insert_default().fields = Some(ChromaRows::Regions {
            origin: (crop.x as usize, crop.y as usize),
            tile: (tw as usize, th as usize),
            stride: (w / tw) as usize,
            mask,
        });
        Ok(self)
    }

    #[inline]
    fn field_at(&self, x: usize, y: usize) -> bool {
        self.auxiliary
            .as_ref()
            .and_then(|a| a.fields.as_ref())
            .is_some_and(|m| m.field(x, y))
    }

    #[inline]
    pub(super) fn chroma_row(&self, x: usize, y: usize, regular: usize) -> usize {
        if self.field_at(x, y) {
            let row = (regular & !1) + (y & 1);
            // A 4k+2-line visible frame ends with a lone top-field chroma
            // row. Extend the last visible bottom-field row at that edge.
            // Never read coded padding or take chroma from the other field.
            if row < self.height.div_ceil(2) as usize {
                row
            } else {
                row - 2
            }
        } else {
            regular
        }
    }

    pub(super) fn luma_row(&self, x: u32, regular: u32) -> u32 {
        if self.field_at(x as usize, regular as usize) {
            // For chroma plane row 2k+p, choose luma row 4k+p.
            (regular & !3) + ((regular >> 1) & 1)
        } else {
            regular
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ChannelView, ColorConversion, DecodedVideoFrame, DefaultMatrix};

    fn planes() -> VideoPlanes {
        VideoPlanes::try_from_wide(
            (3, 1),
            PlaneLayout::Yuv422,
            10,
            [vec![64, 512, 940], vec![512; 2], vec![512; 2]],
            || false,
        )
        .unwrap()
    }

    #[test]
    fn cropped_field_chroma_tracks_physical_rows_and_rejects_bad_maps() {
        use crate::model::{BlockRect, PictureGeometry};
        let g = PictureGeometry {
            coded_width: 32,
            coded_height: 64,
            crop: BlockRect {
                x: 14,
                y: 28,
                width: 4,
                height: 8,
            },
        };
        let planes = VideoPlanes::try_from_wide(
            (4, 8),
            PlaneLayout::Yuv420,
            10,
            [vec![0; 32], vec![1; 8], vec![2; 8]],
            || false,
        )
        .unwrap();
        let mask = vec![false, true, true, false];
        for (tile, flags) in [
            ((0, 32), mask.clone()),
            ((16, 0), mask.clone()),
            ((16, 32), vec![true; 3]),
        ] {
            assert!(matches!(
                planes.clone().with_field_chroma(g, tile, flags),
                Err(PlaneError::ChromaRows)
            ));
        }
        let mut odd = g;
        odd.crop.y = 30;
        assert!(
            planes
                .clone()
                .with_field_chroma(odd, (16, 32), mask.clone())
                .is_err()
        );
        let planes = planes.with_field_chroma(g, (16, 32), mask).unwrap();
        for (x, expected) in [(0, [0, 0, 1, 1, 2, 3, 2, 3]), (2, [0, 1, 0, 1, 2, 2, 3, 3])] {
            for (y, row) in expected.into_iter().enumerate() {
                assert_eq!(planes.chroma_row(x, y, y / 2), row);
                let luma = planes.luma_row(x as u32, (row * 2) as u32) as usize;
                assert_eq!(planes.chroma_row(x, luma, luma / 2), row);
            }
        }
    }

    #[test]
    fn whole_field_chroma_round_trips_partial_bottom_groups_without_crossing_fields() {
        for height in 1..=102u32 {
            let h = height as usize;
            let rows = h.div_ceil(2);
            let result = VideoPlanes::try_from_wide(
                (2, height),
                PlaneLayout::Yuv420,
                10,
                [vec![0; 2 * h], vec![1; rows], vec![2; rows]],
                || false,
            )
            .unwrap()
            .with_interleaved_chroma();
            if rows < 2 {
                assert!(matches!(result, Err(PlaneError::ChromaRows)));
                continue;
            }
            let p = result.unwrap();
            for y in 0..h {
                let row = p.chroma_row(1, y, y / 2);
                assert!(row < rows);
                assert_eq!(row % 2, y % 2);
                let same_field = (0..rows)
                    .filter(|r| r % 2 == y % 2)
                    .nth(y / 4)
                    .unwrap_or(rows - 2);
                assert_eq!(row, same_field);
            }
            for row in 0..rows {
                let y = p.luma_row(0, (2 * row) as u32) as usize;
                assert!(y < h);
                assert_eq!(p.chroma_row(0, y, y / 2), row);
            }
        }
    }

    #[test]
    fn owned_planes_validate_all_visible_samples_and_support_cancellation() {
        let y = vec![4095; 3];
        let ptr = y.as_ptr();
        let p = VideoPlanes::try_from_wide(
            (3, 1),
            PlaneLayout::Monochrome,
            12,
            [y, vec![], vec![]],
            || false,
        )
        .unwrap();
        assert_eq!(p.as_u16().unwrap()[0].as_ptr(), ptr);
        assert_eq!(p.alpha(), None);
        for (depth, shape, value) in [
            (8, 0, 0),
            (17, 0, 0),
            (15, 0, 32768),
            (12, 1, 0),
            (12, 0, 4096),
        ] {
            assert!(
                VideoPlanes::try_from_wide(
                    (3, 1),
                    PlaneLayout::Monochrome,
                    depth,
                    [vec![value; 3], vec![0; shape], vec![]],
                    || false
                )
                .is_err()
            );
        }
        assert!(matches!(
            VideoPlanes::try_from_wide(
                (3, 1),
                PlaneLayout::Yuv422,
                10,
                [vec![0; 3], vec![0; 1], vec![0; 2]],
                || false
            ),
            Err(PlaneError::Shape(Component::Cb))
        ));
        assert!(matches!(
            VideoPlanes::try_from_wide(
                (1, 1),
                PlaneLayout::Monochrome,
                12,
                [vec![0], vec![], vec![]],
                || true
            ),
            Err(PlaneError::Cancelled)
        ));
    }

    #[test]
    fn opacity_has_its_own_precision_and_component_views_remain_opaque() {
        for (depth, mid, max) in [(8, 128, 255), (16, 32768, 65535)] {
            let frame = DecodedVideoFrame {
                planes: planes()
                    .with_alpha(depth, vec![0, mid, max], || false)
                    .unwrap(),
                blocks: None,
                block_error: None,
                picture_hash: None,
                pts_ms: 0,
                label: String::new(),
                color: ColorConversion::new(Default::default(), DefaultMatrix::Bt709),
            };
            assert_eq!(
                frame.probe_pixel(1, 0).unwrap().alpha,
                Some(AlphaSample {
                    bit_depth: depth,
                    value: mid
                })
            );
            assert!(frame.probe_pixel(3, 0).is_none());
            for bytes in [
                frame.to_rgba(ChannelView::Rgb),
                frame.to_bgra(ChannelView::Rgb),
            ] {
                assert_eq!([bytes[3], bytes[7], bytes[11]], [0, 128, 255]);
            }
            assert!(
                frame
                    .to_bgra(ChannelView::LumaY)
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|p| p[3] == 255)
            );
        }
        for (depth, data) in [(12, vec![0; 3]), (8, vec![256; 3]), (16, vec![0; 2])] {
            assert!(planes().with_alpha(depth, data, || false).is_err());
        }
        assert!(matches!(
            planes().with_alpha(8, vec![255; 3], || true),
            Err(PlaneError::Cancelled)
        ));
    }
}
