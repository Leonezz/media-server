//! H.264 §8.1. A picture has either one joint coding process or three
//! independent monochrome processes. Slice indices always address the
//! original access unit, regardless of the order in which planes occur.

use std::sync::Arc;

use super::{
    Capture, Geometry, Macroblock, Observation, Pixels, Result, SliceInfo, check_cancelled,
    deblock, probe::Probe, reference::Store,
};
use crate::picture::{Parity, Picture, PictureTracker};

pub(super) struct Process {
    pub pixels: Pixels,
    pub blocks: Vec<Macroblock>,
    pub probe: Option<Probe>,
}

impl Process {
    pub fn new(geometry: Geometry, field: bool, capture: Capture) -> Result<Self> {
        let probe = capture.point.map(|p| Probe::new(geometry, p)).transpose()?;
        let mut blocks = vec![Macroblock::new(u32::MAX, u32::MAX); geometry.count()];
        if field {
            // Both parities have their own rows, even before the first
            // macroblock in either field has been decoded.
            for mb in &mut blocks {
                mb.field_coded = true;
            }
        }
        Ok(Self {
            pixels: Pixels::new(geometry),
            blocks,
            probe,
        })
    }

    pub fn filter(
        &mut self,
        picture: &Picture,
        infos: &[SliceInfo],
        field: Option<Parity>,
        cancel: &mut dyn FnMut() -> bool,
    ) -> Result<()> {
        deblock::picture(
            &mut self.pixels,
            &self.blocks,
            picture,
            infos,
            field,
            self.probe.as_mut(),
            cancel,
        )
    }
}

pub(super) struct Reconstruction {
    geometry: Geometry,
    pub processes: Vec<Process>,
}

pub(super) struct Completed {
    pub pixels: Arc<Pixels>,
    pub observations: Vec<Observation>,
    pub field_chroma: Option<Vec<bool>>,
}

impl Reconstruction {
    pub fn new(
        geometry: Geometry,
        separate: bool,
        field: bool,
        capture: Capture,
        cancel: &mut dyn FnMut() -> bool,
    ) -> Result<Self> {
        let count = if separate { 3 } else { 1 };
        let mut processes = Vec::with_capacity(count);
        let coding = geometry.coding(separate);
        for _ in 0..count {
            check_cancelled(cancel)?;
            processes.push(Process::new(coding, field, capture)?);
        }
        Ok(Self {
            geometry,
            processes,
        })
    }

    /// Stage references only for use by the second field. Each process
    /// reads the first field from its own interleaved destination.
    pub fn complete_first_field(
        &mut self,
        stores: &mut [Store; 3],
        id: u32,
        picture: &Picture,
        infos: &[SliceInfo],
        first: Parity,
        cancel: &mut dyn FnMut() -> bool,
    ) -> Result<()> {
        let separate = self.processes.len() == 3;
        for (i, process) in self.processes.iter_mut().enumerate() {
            process.filter(picture, infos, Some(first), cancel)?;
            if picture.is_reference {
                stores[i].stage_field(
                    id,
                    picture,
                    first,
                    process.pixels.geometry,
                    &process.blocks,
                    separate.then_some(i),
                );
            }
        }
        Ok(())
    }

    /// No plane is published until all of them have full macroblock
    /// coverage, filtering has completed and point observations are valid.
    pub fn finish(
        mut self,
        stores: &mut [Store; 3],
        tracker: &PictureTracker,
        id: u32,
        picture: &Picture,
        capture: Capture,
    ) -> Result<Completed> {
        let field_chroma = self.geometry.field_chroma(&self.processes[0].blocks);
        let separate = self.processes.len() == 3;
        let mut observations = Vec::new();
        if capture.blocks || capture.point.is_some() {
            for (i, process) in self.processes.iter_mut().enumerate() {
                let sample = process
                    .probe
                    .take()
                    .map(|p| p.finish(&process.pixels))
                    .transpose()?;
                observations.push(Observation {
                    colour_plane_id: separate.then_some(i as u8),
                    blocks: None,
                    sample,
                });
            }
        }
        let mut planes = std::mem::take(&mut self.processes[0].pixels.planes);
        for process in &mut self.processes[1..] {
            planes.append(&mut process.pixels.planes);
        }
        let pixels = Arc::new(Pixels {
            geometry: self.geometry,
            planes,
        });
        for (i, process) in self.processes.into_iter().enumerate() {
            stores[i].update(
                tracker,
                id,
                picture,
                &pixels,
                &process.blocks,
                separate.then_some(i),
            );
            if capture.blocks {
                observations[i].blocks = Some(process.blocks);
            }
        }
        Ok(Completed {
            pixels,
            observations,
            field_chroma,
        })
    }
}
