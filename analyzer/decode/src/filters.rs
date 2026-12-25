//! Native filter snapshots for one manual replay. Center a small window
//! across edges, even when the selected transform ends exactly at the edge.

use analyzer_core::model::BlockRect;
use analyzer_playback::{
    model::SampleAdaptiveOffset,
    reconstruction::{
        Component, FilterRegion, FilterSettings, FilterTrace, Reconstruction, SaoMerge,
    },
};

use crate::{DecodedVideoFrame, reconstruction::samples};

pub(crate) struct FilterCapture {
    pub(crate) regions: [FilterRegion; 3],
    pub settings: Option<FilterSettings>,
    pub sao_merge: Option<SaoMerge>,
}

impl FilterCapture {
    pub fn new(point: (u32, u32), crop: BlockRect, layout: analyzer_playback::PlaneLayout) -> Self {
        let regions = Component::ALL.map(|component| {
            let rect = match (
                layout.point(component, point),
                layout.window(component, crop),
            ) {
                (Some((x, y)), Some(window)) => {
                    let n = window.width.min(window.height).min(8);
                    let origin = |pos: u32, min, size| {
                        pos.saturating_sub(n / 2).clamp(min, min + (size - n))
                    };
                    BlockRect {
                        x: origin(x, window.x, window.width),
                        y: origin(y, window.y, window.height),
                        width: n,
                        height: n,
                    }
                }
                _ => BlockRect {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 0,
                },
            };
            FilterRegion {
                rect,
                pre_filter: Vec::new(),
                deblocked: Vec::new(),
                after_sao: None,
            }
        });
        Self {
            regions,
            settings: None,
            sao_merge: None,
        }
    }

    pub fn pre_filter<T: Copy + Into<u16>>(&mut self, c: usize, plane: &[T], stride: usize) {
        let region = &mut self.regions[c];
        region.pre_filter = samples(plane, stride, region.rect);
    }

    pub fn deblocked<T: Copy + Into<u16>>(&mut self, c: usize, plane: &[T], stride: usize) {
        let region = &mut self.regions[c];
        region.deblocked = samples(plane, stride, region.rect);
    }

    pub fn after_sao(&mut self, c: usize, plane: &[u16], stride: usize) {
        let region = &mut self.regions[c];
        region.after_sao = Some(samples(plane, stride, region.rect));
    }

    pub fn finish(
        self,
        map: &analyzer_playback::BlockMap,
        frame: &DecodedVideoFrame,
        reconstruction: &Reconstruction,
        rows: analyzer_core::model::SampleRows,
    ) -> Result<Box<FilterTrace>, &'static str> {
        let settings = self.settings.ok_or("Missing loop filter settings")?;
        let crop = map.picture_geometry().crop;
        let depth = reconstruction.bit_depth;
        if !(8..=16).contains(&depth)
            || frame.source_bit_depth() != depth
            || reconstruction.layout != frame.layout()
        {
            return Err("Unexpected filter sample format");
        }
        let evidence = map.at(0, 0).ok_or("Missing filter grid")?.evidence;
        let adaptive = evidence.filters.is_some();
        let (deblock, sao) = match (adaptive, settings) {
            (false, FilterSettings::SliceOffsets { disable_idc, .. }) => (disable_idc != 1, false),
            (
                true,
                FilterSettings::Adaptive {
                    picture_deblock,
                    picture_sao,
                    ..
                },
            ) => (picture_deblock, picture_sao),
            _ => return Err("Loop filters disagree with the retained grid"),
        };
        for component in Component::ALL {
            let region = &self.regions[component as usize];
            if (frame.layout().sampling(component).is_none()
                || evidence.colour_plane.is_some_and(|c| c != component))
                && (!region.pre_filter.is_empty()
                    || !region.deblocked.is_empty()
                    || region.after_sao.is_some())
            {
                return Err("Unexpected samples for an absent component");
            }
        }
        for &component in frame.layout().components() {
            if evidence.colour_plane.is_some_and(|c| c != component) {
                continue;
            }
            let c = component as usize;
            let region = &self.regions[c];
            let window = frame
                .layout()
                .window(component, crop)
                .ok_or("Missing visible component")?;
            let area = region.rect;
            let n = area.width as usize;
            let max = u16::MAX >> (16 - depth);
            let valid = |v: &[u16]| v.len() == n * n && v.iter().all(|&v| v <= max);
            if n == 0
                || area.width != area.height
                || !valid(&region.pre_filter)
                || !valid(&region.deblocked)
                || region.after_sao.is_some() != adaptive
                || !valid(region.output())
            {
                return Err("Incomplete or out-of-range loop filter samples");
            }
            for (i, &output) in region.output().iter().enumerate() {
                let x = area.x + (i % n) as u32;
                let y = area.y + (i / n) as u32;
                let before = region.pre_filter[i];
                let middle = region.deblocked[i];
                // The region can cross a CTU, a transform or a bypass boundary.
                // Never apply the locked point's settings to its neighbors.
                if let Ok(block) = &reconstruction.planes[c] {
                    let dx = x.wrapping_sub(block.rect.x);
                    let dy = y.wrapping_sub(block.rect.y);
                    if dx < block.rect.width
                        && dy < block.rect.height
                        && block.pre_filter[(dy * block.rect.width + dx) as usize] != before
                    {
                        return Err("Filter input disagrees with the reconstructed block");
                    }
                }
                // A field window can cross into a frame-coded neighbour.
                // Compare the exact plane rows, independently of the
                // neighbouring block's chroma upsampling policy.
                let line = rows
                    .display_row(y)
                    .ok_or("Filter line outside the picture")?;
                let pos = x
                    .checked_sub(window.x)
                    .zip(line.checked_sub(window.y))
                    .ok_or("Filter position outside the preview")?;
                let (bypass, sao_off) = if adaptive {
                    let (u, v) = frame
                        .layout()
                        .visible_luma(component, crop, (x, line))
                        .ok_or("Missing filter position")?;
                    let site = map
                        .at(u, v)
                        .and_then(|b| b.evidence.filters)
                        .ok_or("Missing filter cell")?;
                    (site.bypass, site.sao[c] == SampleAdaptiveOffset::Off)
                } else {
                    (false, true)
                };
                if ((!deblock || bypass) && before != middle)
                    || ((!sao || bypass || sao_off) && middle != output)
                {
                    return Err("A disabled or bypassed filter changed a sample");
                }
                let shown = frame
                    .component_sample(component, pos)
                    .ok_or("Filter output outside the preview")?;
                if output != shown {
                    return Err("Filtered sample disagrees with the displayed picture");
                }
            }
        }
        Ok(Box::new(FilterTrace {
            settings,
            planes: self.regions,
        }))
    }
}

#[cfg(test)]
mod tests {
    use analyzer_core::{ByteSource, FrameId};

    use super::*;
    use crate::{VideoDecoder, prediction::rect};

    #[test]
    fn tiny_crops_keep_the_last_visible_luma_and_chroma_samples() {
        let capture = FilterCapture::new(
            (13, 9),
            rect(8, 6, 6, 4),
            analyzer_playback::PlaneLayout::Yuv420,
        );
        assert_eq!(capture.regions[0].rect, rect(10, 6, 4, 4));
        assert_eq!(capture.regions[0].index_at((13, 9)), Some(15));
        for area in &capture.regions[1..] {
            assert_eq!(area.rect, rect(5, 3, 2, 2));
            assert_eq!(area.index_at((6, 4)), Some(3));
            assert_eq!(area.index_at((4, 4)), None);
        }
    }

    #[test]
    fn reject_partial_or_inconsistent_observations_even_when_the_lock_matches() {
        let bytes = include_bytes!("../tests/translation.h265");
        let input = ByteSource::from_bytes("test.h265", bytes.as_slice().into());
        let session =
            analyzer_inputs::Inputs::from_source(input, analyzer_inputs::formats::HEVC_ANNEX_B)
                .unwrap();
        let id = FrameId(4);
        let state = crate::playback().video().decode_frame(&session, id);
        let frame = state.frame().unwrap();
        let trace = crate::playback()
            .video()
            .trace_prediction(&session, id, frame, (32, 32), || false)
            .unwrap();
        let map = frame.blocks.as_ref().unwrap();
        let valid = trace.filters.unwrap();
        let check = |change: fn(&mut FilterRegion)| {
            let mut capture =
                FilterCapture::new(trace.coded, map.picture_geometry().crop, frame.layout());
            capture.settings = Some(valid.settings);
            capture.regions = valid.planes.clone();
            change(&mut capture.regions[1]);
            capture.finish(map, frame, &trace.reconstruction, trace.block.evidence.rows)
        };
        assert_eq!(check(|_| {}).unwrap(), valid);
        assert!(check(|r| r.after_sao = None).is_err());
        assert!(check(|r| r.pre_filter.clear()).is_err());
        assert!(check(|r| r.deblocked[0] = 256).is_err());
        assert!(check(|r| r.deblocked[0] ^= 1).is_err());
        assert!(check(|r| r.after_sao.as_mut().unwrap()[0] ^= 1).is_err());
        assert!(
            check(|r| {
                r.pre_filter[0] ^= 1;
                r.deblocked[0] ^= 1;
                r.after_sao.as_mut().unwrap()[0] ^= 1;
            })
            .is_err()
        );
    }
}
