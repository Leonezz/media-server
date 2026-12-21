//! One request owns its observations, including reference IDs resolved by
//! the selected slice. No global hooks or retained decoder surfaces.

use analyzer_core::{
    FrameId,
    model::{BlockRect, PictureGeometry},
};
use analyzer_playback::{
    dependencies::{InputGroup, InputKind, PlaneInputs, Point, ReadRole, SampleInputs, SampleRead},
    prediction::{Decision, PredictionUnit},
    reconstruction::{Component, FilterTrace, Reconstruction},
};

pub(crate) struct InputCapture {
    pub point: Point,
    pub slots: [Vec<Option<FrameId>>; 2],
    depth: u8,
    layout: analyzer_playback::PlaneLayout,
    data: Box<SampleInputs>,
}

impl InputCapture {
    pub fn new(
        point: Point,
        geometry: PictureGeometry,
        lists: &[Vec<Option<FrameId>>; 2],
        depth: u8,
        layout: analyzer_playback::PlaneLayout,
    ) -> Self {
        Self {
            point,
            slots: lists.clone(),
            layout,
            depth,
            data: Box::new(SampleInputs {
                geometry,
                planes: Default::default(),
            }),
        }
    }

    pub fn selected(&self, c: usize) -> Option<Point> {
        self.layout.point(*Component::ALL.get(c)?, self.point)
    }

    #[cfg(test)]
    pub fn plane(&self, c: usize) -> &PlaneInputs {
        &self.data.planes[c]
    }

    pub fn fail(&mut self, c: usize, message: &'static str) {
        self.data.planes[c].issue.get_or_insert(message);
    }

    pub fn check_edge(&mut self, c: usize, vertical: bool, actual: u16) {
        if let Some(InputGroup {
            kind:
                InputKind::Deblock {
                    vertical: dir,
                    after,
                    ..
                },
            ..
        }) = self.data.planes[c].groups.last()
            && *dir == vertical
            && *after != actual
        {
            self.fail(c, "Deblocking kernel disagrees with the observed segment");
        }
    }

    pub fn record(&mut self, c: usize, kind: InputKind, reads: Vec<SampleRead>) {
        // A picture can have many partitions, but this point can be written
        // by just one predictor and a bounded number of local filter passes.
        let plane = &mut self.data.planes[c];
        if plane.groups.len() >= 12 || reads.len() > 129 {
            self.fail(c, "Too many inputs at the selected sample");
        } else {
            plane.groups.push(InputGroup { kind, reads });
        }
    }

    /// Call before missing references are filled, smoothed or replicated.
    /// The availability masks apply to the gather, not to the coded crop.
    pub fn intra<T: Copy + Into<u16>>(
        &mut self,
        c: usize,
        block: BlockRect,
        mode: u8,
        top: impl Iterator<Item = Option<T>>,
        left: impl Iterator<Item = Option<T>>,
        corner: Option<T>,
    ) {
        let Some((x, y)) = self.selected(c) else {
            return;
        };
        if x.wrapping_sub(block.x) >= block.width || y.wrapping_sub(block.y) >= block.height {
            return;
        }
        let (x, y) = (block.x, block.y);
        let mut reads = Vec::new();
        if let Some(value) = corner {
            reads.push(SampleRead::new(
                (x - 1, y - 1),
                value.into(),
                ReadRole::Corner,
            ));
        }
        for (i, value) in top.enumerate() {
            if let Some(value) = value {
                reads.push(SampleRead::new(
                    (x + i as u32, y - 1),
                    value.into(),
                    ReadRole::Top,
                ));
            }
        }
        for (i, value) in left.enumerate() {
            if let Some(value) = value {
                reads.push(SampleRead::new(
                    (x - 1, y + i as u32),
                    value.into(),
                    ReadRole::Left,
                ));
            }
        }
        let default_value = reads.is_empty().then_some(1 << (self.depth - 1));
        self.record(
            c,
            InputKind::Intra {
                block,
                mode,
                default_value,
            },
            reads,
        );
    }

    pub fn finish(
        mut self,
        unit: &PredictionUnit,
        reconstruction: &Reconstruction,
        filters: Option<&FilterTrace>,
    ) -> Box<SampleInputs> {
        for c in 0..3 {
            let Some(point) = self.selected(c) else {
                continue;
            };
            let plane = &mut self.data.planes[c];
            if let Err(reason) = verify(plane, unit, &self.slots, c, point, reconstruction, filters)
            {
                plane.issue.get_or_insert(reason);
            }
        }
        self.data
    }
}

fn verify(
    plane: &PlaneInputs,
    unit: &PredictionUnit,
    slots: &[Vec<Option<FrameId>>; 2],
    c: usize,
    point: Point,
    reconstruction: &Reconstruction,
    filters: Option<&FilterTrace>,
) -> Result<(), &'static str> {
    let mut inter = [false; 2];
    let mut intra = 0;
    let block = reconstruction.planes[c].as_ref().map_err(|e| *e)?;
    let col = point.0.wrapping_sub(block.rect.x);
    let row = point.1.wrapping_sub(block.rect.y);
    if col >= block.rect.width || row >= block.rect.height {
        return Err("Missing reconstruction sample");
    }
    let mut value = block.pre_filter[(row * block.rect.width + col) as usize];
    let mut last_edge = None;
    let mut sao = false;
    for group in &plane.groups {
        match group.kind {
            InputKind::Inter {
                list,
                slot,
                frame,
                motion_qpel,
                ..
            } => {
                let motion = unit.motion[list].ok_or("Unexpected reference list")?;
                if inter[list]
                    || group.reads.is_empty()
                    || slot != usize::from(motion.ref_idx)
                    || slots[list].get(slot) != Some(&Some(frame))
                    || motion_qpel != [motion.dx, motion.dy]
                {
                    return Err("Interpolation inputs disagree with selected motion");
                }
                inter[list] = true;
            }
            InputKind::Intra { .. } => intra += 1,
            InputKind::Deblock {
                order,
                before,
                after,
                ..
            } => {
                if sao || last_edge.is_some_and(|last| last >= order) || value != before {
                    return Err("Discontinuous deblocking inputs");
                }
                last_edge = Some(order);
                value = after;
            }
            InputKind::Sao { before, after, .. } => {
                let from_filter = filters.and_then(|f| {
                    let r = &f.planes[c];
                    r.index_at(point).map(|i| r.deblocked[i])
                });
                if sao || value != before || from_filter != Some(before) {
                    return Err("Discontinuous SAO inputs");
                }
                sao = true;
                value = after;
            }
        }
    }
    if unit.motion.map(|m| m.is_some()) != inter
        || intra != usize::from(matches!(unit.decision, Decision::Intra { .. }))
    {
        return Err("Incomplete prediction inputs");
    }
    let region = &filters.ok_or("Missing verified filter stages")?.planes[c];
    let i = region.index_at(point).ok_or("Missing native output")?;
    if region.output()[i] != value {
        return Err("Filter inputs disagree with the native output");
    }
    Ok(())
}
