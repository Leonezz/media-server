//! One block per component, scoped to the same replay as the selected PU.
//! A missing observation must never turn into an inferred all-zero transform.

use analyzer_core::model::BlockRect;
use analyzer_playback::reconstruction::{
    Component, DcGroup, Reconstruction, ReconstructionBlock, ResidualSource, TransformKind,
};

use crate::prediction::rect;

pub(crate) struct ReconstructionCapture {
    point: (u32, u32),
    depth: u8,
    layout: analyzer_playback::PlaneLayout,
    planes: [Option<Result<ReconstructionBlock, &'static str>>; 3],
}

pub(crate) fn samples<T: Copy + Into<u16>>(
    plane: &[T],
    stride: usize,
    area: BlockRect,
) -> Vec<u16> {
    let (x, y) = (area.x as usize, area.y as usize);
    let (width, height) = (area.width as usize, area.height as usize);
    let Some(bottom) = y.checked_add(height) else {
        return Vec::new();
    };
    if stride == 0
        || width == 0
        || height == 0
        || x.checked_add(width).is_none_or(|right| right > stride)
        || bottom > plane.len() / stride
    {
        return Vec::new();
    }
    let mut values = Vec::with_capacity(width * height);
    for row in y..bottom {
        let start = row * stride + x;
        values.extend(plane[start..start + width].iter().copied().map(Into::into));
    }
    values
}

impl ReconstructionCapture {
    pub fn new(point: (u32, u32), depth: u8, layout: analyzer_playback::PlaneLayout) -> Self {
        Self {
            point,
            depth,
            layout,
            planes: [const { None }; 3],
        }
    }

    pub fn selected(&self, c: usize, x: usize, y: usize, n: usize) -> Option<BlockRect> {
        let (px, py) = self.layout.point(Component::ALL[c], self.point)?;
        ((px as usize).wrapping_sub(x) < n && (py as usize).wrapping_sub(y) < n)
            .then(|| rect(x, y, n, n))
    }

    pub(crate) fn record(&mut self, c: usize, block: ReconstructionBlock) {
        self.planes[c] = Some(if self.planes[c].is_some() {
            Err("Overlapping reconstruction blocks")
        } else {
            Ok(block)
        });
    }

    pub fn applied(
        &mut self,
        c: usize,
        rect: BlockRect,
        source: ResidualSource,
        predictor: Vec<u16>,
        residual: Vec<i32>,
    ) {
        self.record(
            c,
            ReconstructionBlock {
                rect,
                source,
                dc: None,
                predictor,
                residual,
                pre_filter: Vec::new(),
            },
        );
    }

    pub(crate) fn direct(
        &mut self,
        c: usize,
        rect: BlockRect,
        source: ResidualSource,
        dc: Option<DcGroup>,
    ) {
        self.record(
            c,
            ReconstructionBlock {
                rect,
                source,
                dc,
                predictor: Vec::new(),
                residual: Vec::new(),
                pre_filter: Vec::new(),
            },
        );
    }

    pub fn uncoded(&mut self, c: usize, x: usize, y: usize, n: usize, dc: Option<DcGroup>) {
        if let Some(area) = self.selected(c, x, y, n) {
            self.direct(c, area, ResidualSource::Uncoded, dc);
        }
    }

    pub fn coding_unit(&mut self, x: usize, y: usize, n: usize, source: ResidualSource) {
        if self.selected(0, x, y, n).is_some() {
            for component in Component::ALL {
                let Some((sx, sy)) = self.layout.sampling(component) else {
                    continue;
                };
                self.direct(
                    component as usize,
                    rect(x >> sx, y >> sy, n >> sx, n >> sy),
                    source.clone(),
                    None,
                );
            }
        }
    }

    /// Read independently from the completed picture immediately before filtering.
    pub fn pre_filter<T: Copy + Into<u16>>(&mut self, c: usize, plane: &[T], stride: usize) {
        if let Some(Ok(block)) = &mut self.planes[c] {
            block.pre_filter = samples(plane, stride, block.rect);
            // These paths wrote prediction directly into the picture. Only an
            // explicit decoder decision justifies the zero residual.
            if matches!(
                block.source,
                ResidualSource::Uncoded | ResidualSource::Skip | ResidualSource::NoTransformTree
            ) {
                block.predictor.clone_from(&block.pre_filter);
                block.residual = vec![0; block.pre_filter.len()];
            }
        }
    }

    pub fn finish(mut self) -> Box<Reconstruction> {
        Box::new(Reconstruction {
            layout: self.layout,
            bit_depth: self.depth,
            planes: Component::ALL.map(|component| {
                let block = self.planes[component as usize]
                    .take()
                    .ok_or("Decoder did not expose this reconstruction block")??;
                let sampling = self.layout.sampling(component).ok_or("Absent component")?;
                verify(&block, self.depth, sampling)?;
                Ok(block)
            }),
        })
    }
}

fn verify(block: &ReconstructionBlock, depth: u8, sampling: (u8, u8)) -> Result<(), &'static str> {
    let n = block.rect.width as usize;
    let height = block.rect.height as usize;
    let len = n.saturating_mul(height);
    // 4:2:2 coding units are twice as tall as they are wide in the
    // chroma planes. Individual transforms remain square.
    let direct = matches!(
        block.source,
        ResidualSource::Pcm
            | ResidualSource::Palette(_)
            | ResidualSource::Skip
            | ResidualSource::NoTransformTree
            | ResidualSource::Uncoded
    );
    let max = (1i64 << depth) - 1;
    let in_range = |v: &u16| i64::from(*v) <= max;
    if !matches!(n, 4 | 8 | 16 | 32 | 64)
        || !(height == n || (direct && sampling == (1, 0) && height == 2 * n && height <= 64))
        || block.pre_filter.len() != len
        || !block.pre_filter.iter().all(in_range)
    {
        return Err("Incomplete or out-of-range pre-filter samples");
    }
    if let ResidualSource::Palette(samples) = &block.source
        && samples.len() != len
    {
        return Err("Missing palette decisions for pre-filter samples");
    }
    if !block.source.has_predictor() {
        return Ok(());
    }
    if block.predictor.len() != len
        || block.residual.len() != len
        || !block.predictor.iter().all(in_range)
        || !(0..len).all(|i| {
            (i64::from(block.predictor[i]) + i64::from(block.residual[i])).clamp(0, max)
                == i64::from(block.pre_filter[i])
        })
    {
        return Err("Prediction plus residual disagrees with pre-filter samples");
    }
    if let ResidualSource::AdaptiveColour {
        before,
        transform,
        bypass,
        ..
    } = &block.source
        && (before.len() != len
            || transform
                .as_ref()
                .is_some_and(|t| (t.kind == TransformKind::TransquantBypass) != *bypass))
    {
        return Err("Incomplete adaptive colour transform inputs");
    }
    if let ResidualSource::Coded(t)
    | ResidualSource::AdaptiveColour {
        transform: Some(t), ..
    }
    | ResidualSource::CrossComponent {
        transform: Some(t), ..
    } = &block.source
    {
        let bypass = t.kind == TransformKind::TransquantBypass;
        if t.levels.len() != len
            || t.dequantized.as_ref().is_some_and(|v| v.len() != len)
            || bypass != t.dequantized.is_none()
            || bypass != t.qp.is_none()
            || t.before_modification
                .as_ref()
                .is_some_and(|v| v.len() != len)
            || !valid_scan(&t.scan_to_raster, len, block.dc.is_some())
        {
            return Err("Incomplete transform coefficients");
        }
    }
    if let Some(dc) = &block.dc {
        let size = dc.levels.len();
        let routed = if dc.hadamard.is_empty() && dc.dequantized.is_empty() {
            // In AVC lossless mode the separate coefficient is routed
            // directly, before any horizontal or vertical residual DPCM.
            match &block.source {
                ResidualSource::Coded(t) if t.kind == TransformKind::TransquantBypass => {
                    dc.levels.get(dc.selected)
                        == t.before_modification
                            .as_ref()
                            .unwrap_or(&block.residual)
                            .first()
                }
                ResidualSource::Uncoded => dc.levels.iter().all(|&v| v == 0),
                _ => false,
            }
        } else {
            let input = match &block.source {
                ResidualSource::Coded(t) => t.dequantized.as_ref().and_then(|v| v.first()),
                _ => Some(&0),
            };
            dc.hadamard.len() == size
                && dc.dequantized.len() == size
                && dc.dequantized.get(dc.selected) == input
        };
        if n != 4
            || !matches!(
                (sampling, dc.columns, size),
                ((1, 1), 2, 4) | ((1, 0), 2, 8) | ((0, 0), 4, 16)
            )
            || !valid_scan(&dc.scan_to_raster, size, false)
            || dc.selected >= size
            || !routed
        {
            return Err("Inconsistent DC group");
        }
    }
    Ok(())
}

fn valid_scan(scan: &[u16], len: usize, separate_dc: bool) -> bool {
    let mut seen = [false; 32 * 32];
    seen[0] = separate_dc;
    len <= seen.len()
        && scan.len() + usize::from(separate_dc) == len
        && scan.iter().all(|&i| {
            let i = usize::from(i);
            i < len && !std::mem::replace(&mut seen[i], true)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_playback::reconstruction::{Scan, Transform};

    fn transform() -> Transform {
        Transform {
            kind: TransformKind::Dct,
            qp: Some(26),
            scan: Scan::Horizontal,
            scan_to_raster: (0..16).collect(),
            levels: vec![1; 16],
            dequantized: Some(vec![32; 16]),
            before_modification: None,
        }
    }

    #[test]
    fn reading_a_rectangular_window_checks_both_axes() {
        let plane = [0u8, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
        assert_eq!(samples(&plane, 4, rect(1, 1, 3, 2)), [5, 6, 7, 9, 10, 11]);
        for area in [
            rect(1, 1, 3, 3),
            rect(2, 1, 3, 1),
            rect(1, 1, 3, 0),
            rect(u32::MAX as usize, 0, 2, 1),
            rect(0, u32::MAX as usize, 1, 2),
        ] {
            assert!(samples(&plane, 4, area).is_empty());
        }
        assert!(samples(&plane, 0, rect(0, 0, 1, 1)).is_empty());
    }

    #[test]
    fn missing_duplicate_and_partial_blocks_cannot_synthesize_a_predictor() {
        let mut capture =
            ReconstructionCapture::new((9, 9), 8, analyzer_playback::PlaneLayout::Yuv420);
        capture.uncoded(0, 0, 0, 4, None);
        capture.uncoded(1, 4, 4, 4, None);
        capture.uncoded(1, 4, 4, 4, None);
        capture.uncoded(2, 4, 4, 4, None);
        for c in 0..3 {
            capture.pre_filter(c, &[27u8; 63], 8);
        }
        let [a, b, c] = capture.finish().planes.map(Result::unwrap_err);
        assert!(a.contains("did not expose"));
        assert!(b.contains("Overlapping"));
        assert!(c.contains("Incomplete"));
    }

    #[test]
    fn clipping_checks_every_sample_at_native_depth_and_keeps_errors_local() {
        let mut capture =
            ReconstructionCapture::new((0, 0), 10, analyzer_playback::PlaneLayout::Yuv420);
        let mut residual = vec![24; 16];
        residual[15] = 32;
        for c in 0..3 {
            capture.applied(
                c,
                rect(0, 0, 4, 4),
                ResidualSource::Coded(Box::new(transform())),
                vec![998; 16],
                residual.clone(),
            );
        }
        let mut data = [1022u16; 16];
        capture.pre_filter(0, &data, 4); // Last reconstructed sample disagrees.
        data[15] = 1023;
        capture.pre_filter(1, &data, 4);
        data[15] = 1024;
        capture.pre_filter(2, &data, 4);
        let [y, cb, cr] = capture.finish().planes;
        assert!(y.unwrap_err().contains("disagrees"));
        assert_eq!(cb.unwrap().residual[15], 32);
        assert!(cr.unwrap_err().contains("out-of-range"));
    }

    #[test]
    fn invalid_scan_and_missing_inverse_input_are_not_partial_observations() {
        let mut capture =
            ReconstructionCapture::new((0, 0), 8, analyzer_playback::PlaneLayout::Yuv420);
        for c in 0..3 {
            let mut t = transform();
            match c {
                0 => t.scan_to_raster[3] = 2,
                1 => t.scan_to_raster[4] = 16,
                _ => t.dequantized = None,
            }
            capture.applied(
                c,
                rect(0, 0, 4, 4),
                ResidualSource::Coded(Box::new(t)),
                vec![128; 16],
                vec![1; 16],
            );
            capture.pre_filter(c, &[129u8; 16], 4);
        }
        assert!(capture.finish().planes.iter().all(Result::is_err));
    }
}
