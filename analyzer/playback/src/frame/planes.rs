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
    alpha: Option<Box<AlphaPlane>>,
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

    /// Adopt tightly packed 9–14 bit storage directly from a decoder.
    /// Padding and samples for absent components are not part of the view.
    pub fn try_from_wide(
        (width, height): (u32, u32),
        layout: PlaneLayout,
        depth: u8,
        data: [Vec<u16>; 3],
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<Self, PlaneError> {
        Self::check_size(width, height)?;
        if !(9..=14).contains(&depth) {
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
            alpha: None,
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
        self.alpha = Some(Box::new(AlphaPlane { depth, values }));
        Ok(self)
    }

    pub fn alpha(&self) -> Option<(u8, &[u16])> {
        self.alpha
            .as_ref()
            .map(|plane| (plane.depth, plane.values.as_slice()))
    }

    pub(super) fn opacity(&self, i: usize) -> Option<AlphaSample> {
        let a = self.alpha.as_ref()?;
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
            alpha: None,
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
        for (depth, shape, value) in [(8, 0, 0), (15, 0, 0), (12, 1, 0), (12, 0, 4096)] {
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
